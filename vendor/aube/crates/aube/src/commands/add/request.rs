//! What a package named on the command line asks of the project it is added to,
//! which may have the dependency already.

use super::manifest::AddManifestOptions;
use super::spec::{ParsedPkgSpec, parse_pkg_spec_with};
use crate::commands::catalog_saving::{CatalogSaving, ToSave, reference};
use crate::commands::member_versions::MemberVersions;
use crate::commands::specifier;
use aube_lockfile::DepType;
use aube_manifest::PackageJson;
use aube_registry::RegistryPackage;
use aube_util::pkg::catalog_name;
use aube_util::{AddConvention, NamedRegistries, NamedRegistry};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// What a project says about the packages it is given by name.
pub(super) struct Project<'a> {
    pub(super) manifest: &'a PackageJson,
    pub(super) catalogs: &'a CatalogSaving,
    pub(super) named_registries: &'a NamedRegistries,
    /// See [`parse_pkg_spec_with`].
    pub(super) links_directories: bool,
    /// Set where every package has to be one of these.
    pub(super) members: Option<&'a MemberVersions>,
}

/// One package of the command, as one project takes it.
pub(super) struct Request {
    /// The spec to look up: the one typed, or `<name>@<what the project declares>`.
    pub(super) text: String,
    pub(super) spec: ParsedPkgSpec,
    /// The version, range, tag or source in the command.
    asked: Option<String>,
    /// What the project declares for the dependency, where that counts.
    declared: Option<String>,
    /// Set for a dependency that `add` doesn't pick a version for.
    pub(super) kept: Option<Kept>,
    /// Whether the range is the one the rest of the workspace declares.
    pub(super) agreed: bool,
    /// Set for a package of one of the project's `namedRegistries`, which is then
    /// the only one to be asked for it.
    pub(super) named: Option<Named>,
    /// Whether the command has the registry first, `work:tool@^1.0.0`. pnpm then saves
    /// the range as it does for a new dependency.
    by_registry: bool,
}

pub(super) struct Named {
    pub(super) registry: Arc<NamedRegistry>,
    /// The declaration that names it, `work:^1.0.0` or `work:tool@^1.0.0`. The one
    /// to be saved differs in its range alone.
    pub(super) like: String,
}

/// What `package.json` has for a dependency already, or the catalog that lists it.
pub(super) struct Kept {
    pub(super) specifier: String,
    /// Whether it stands for a version, range or tag from the registry.
    pub(super) from_registry: bool,
}

impl Request {
    pub(super) fn new(
        project: &Project,
        typed: &str,
        opts: &AddManifestOptions,
    ) -> miette::Result<Self> {
        // `work:tool@^1.0.0` is pnpm's other spelling of `tool@work:^1.0.0`.
        let spelled = project.named_registries.request(typed, "").map(|asked| {
            let (name, alias) = (&asked.package, &asked.registry.alias);
            format!("{name}@{alias}:{name}@{}", asked.range)
        });
        let typed = spelled.as_deref().unwrap_or(typed);
        let mut request = Self {
            text: typed.to_string(),
            spec: parse_pkg_spec_with(typed, project.links_directories)?,
            asked: None,
            declared: None,
            kept: None,
            agreed: false,
            named: None,
            by_registry: spelled.is_some(),
        };
        let key = request.key().to_string();
        if typed != key {
            let asked = typed
                .strip_prefix(&key)
                .and_then(|rest| rest.strip_prefix('@'));
            request.asked = Some(asked.unwrap_or(typed).to_string());
        }
        let manifest = project.manifest;
        request.declared = match opts.convention {
            AddConvention::Pnpm => declared(manifest, &key),
            // npm looks only where it saves the package, so `add -D` takes the
            // latest version of a production dependency. Its `dependencies`
            // include the optional ones.
            AddConvention::Npm => match Placement::of(manifest, &key, opts).section {
                Some(DepType::Production) => manifest
                    .dependencies
                    .get(&key)
                    .or_else(|| manifest.optional_dependencies.get(&key)),
                Some(section) => dependencies(manifest, section).get(&key),
                None => manifest.peer_dependencies.get(&key),
            },
            AddConvention::Bun => None,
        }
        .cloned();
        if let Some(members) = project.members {
            request.take_from(members, &key)?;
            return Ok(request);
        }

        let catalogs = project.catalogs;
        let listed = catalogs.listed(&request.to_save())?.map(str::to_string);
        if let Some(catalog) = listed {
            let entry = catalogs.entry(&catalog, &key).cloned().unwrap_or_default();
            request.kept = Some(Kept {
                specifier: reference(&catalog),
                from_registry: is_from_registry(&entry),
            });
            request.look_up(project, &key, &entry)?;
        } else if typed == key
            && let Some(declared) = request.declared.clone()
        {
            let from_registry = is_from_registry(&declared);
            if from_registry {
                request.look_up(project, &key, &declared)?;
            }
            if opts.convention == AddConvention::Pnpm || !from_registry {
                request.kept = Some(Kept {
                    specifier: declared,
                    from_registry,
                });
            }
        }
        request.route(project, &key);
        Ok(request)
    }

    /// Ask for the project of that name. As in pnpm, it's the one that the project has linked
    /// or gets from elsewhere already, by the same operator, or else by `*`.
    fn take_from(&mut self, members: &MemberVersions, key: &str) -> miette::Result<()> {
        members.version_of(key)?;
        if self.spec.git_spec.is_some() || self.spec.local_spec.is_some() {
            return Err(members.not_found(&self.text));
        }
        let range = self.asked.as_deref().or(self.declared.as_deref());
        let range = range.unwrap_or("*");
        self.spec.range = format!("workspace:{}", specifier::member_range(range));
        self.spec.has_explicit_range = true;
        self.text = format!("{key}@{}", self.spec.range);
        Ok(())
    }

    /// Have `add` look up what `key` is declared as. An empty range asks for what
    /// the name alone does.
    fn look_up(&mut self, project: &Project, key: &str, declared: &str) -> miette::Result<()> {
        if !declared.is_empty() {
            self.text = format!("{key}@{declared}");
            self.spec = parse_pkg_spec_with(&self.text, project.links_directories)?;
        }
        Ok(())
    }

    /// Find the registry the package comes from: the one that the command names, or
    /// else the one of the project's entry or of its catalog's. The default registry
    /// can have another package of that name.
    fn route(&mut self, project: &Project, key: &str) {
        let parse = |spec: &str| project.named_registries.request(spec, key);
        let to_save = self.to_save();
        let has = match to_save.declared {
            Some(declared) if catalog_name(declared).is_none() => Some(declared),
            _ => {
                let entry = project
                    .catalogs
                    .entry(project.catalogs.catalog(&to_save), key);
                entry.map(String::as_str)
            }
        };
        let (like, wanted) = if parse(&self.spec.range).is_some() {
            (self.spec.range.clone(), self.spec.range.clone())
        } else if let Some(like) = has.filter(|spec| parse(spec).is_some())
            && to_save
                .asked
                .is_some_and(|asked| !asked.contains([':', '/']))
        {
            let name = specifier::real_name(key, like);
            let wanted = specifier::with_range(like, name, &self.spec.range);
            (like.to_string(), wanted)
        } else {
            return;
        };
        let Some(asked) = parse(&wanted) else {
            return;
        };
        if asked.package != key {
            self.spec.alias = Some(key.to_string());
            self.spec.name = asked.package;
        }
        self.spec.range = asked.range;
        self.spec.has_explicit_range = true;
        let registry = asked.registry;
        let like = match self.by_registry {
            true => format!("{}:", registry.alias),
            false => like,
        };
        self.named = Some(Named { registry, like });
    }

    /// The package that a registry is asked for.
    pub(super) fn package(&self) -> RegistryPackage {
        let name = self.spec.name.as_str();
        match &self.named {
            Some(named) => RegistryPackage::named(name, named.registry.clone()),
            None => RegistryPackage::configured(name),
        }
    }

    /// The name the package has in `package.json`.
    pub(super) fn key(&self) -> &str {
        self.spec.alias.as_deref().unwrap_or(&self.spec.name)
    }

    /// Whether the project gets something it doesn't have yet.
    pub(super) fn is_new(&self) -> bool {
        self.kept.is_none() || self.declared.is_none()
    }

    pub(super) fn to_save(&self) -> ToSave<'_> {
        ToSave {
            name: self.key(),
            asked: self.asked.as_deref(),
            declared: self.declared.as_deref(),
        }
    }

    /// The range the project declares for this very package.
    pub(super) fn declared_range(&self) -> Option<&str> {
        let declared = self.declared.as_deref().filter(|_| !self.by_registry)?;
        let range = specifier::range_of(declared);
        (specifier::real_name(self.key(), declared) == self.spec.name
            && aube_semver::parse_range(range).is_ok())
        .then_some(range)
    }
}

/// Whether `specifier` is a version, range or tag, behind an `npm:` alias or the
/// name of a registry or not. The others name a folder, a repository or a URL.
pub(super) fn is_from_registry(specifier: &str) -> bool {
    !specifier::range_of(specifier).contains([':', '/'])
}

/// The specs in `packages` that some project of `dirs` doesn't have as it is, so
/// their names are worth a check. A catalog may list a package that no project
/// has yet. What npmjs and OSV say about a name is not about the package of a
/// named registry that shares it.
pub(super) fn new_to_some<'a>(
    dirs: impl IntoIterator<Item = &'a Path>,
    packages: &[String],
    opts: &AddManifestOptions,
) -> miette::Result<Vec<String>> {
    let mut specs = Vec::new();
    for dir in dirs {
        let members = opts.members(dir)?;
        let project = Project {
            manifest: &crate::commands::load_manifest(&dir.join("package.json"))?,
            catalogs: &opts.catalogs(dir)?,
            named_registries: &aube_util::engine_context().named_registries,
            // What a path is saved as says nothing about a name.
            links_directories: true,
            members: members.as_ref(),
        };
        for typed in packages {
            // What fails here fails again when it is added.
            let Ok(request) = Request::new(&project, typed, opts) else {
                continue;
            };
            let is_checked = request.is_new() && request.named.is_none();
            if is_checked && !specs.contains(&request.text) {
                specs.push(request.text);
            }
        }
    }
    Ok(specs)
}

/// What the project declares `name` as. The sections are in pnpm's order, which
/// decides for a name that several of them have.
fn declared<'a>(manifest: &'a PackageJson, name: &str) -> Option<&'a String> {
    section_of(manifest, name).map_or_else(
        || manifest.peer_dependencies.get(name),
        |section| dependencies(manifest, section).get(name),
    )
}

/// The section other than `peerDependencies` that has `name`.
fn section_of(manifest: &PackageJson, name: &str) -> Option<DepType> {
    [DepType::Optional, DepType::Production, DepType::Dev]
        .into_iter()
        .find(|section| dependencies(manifest, *section).contains_key(name))
}

fn dependencies(manifest: &PackageJson, section: DepType) -> &BTreeMap<String, String> {
    match section {
        DepType::Production => &manifest.dependencies,
        DepType::Dev => &manifest.dev_dependencies,
        DepType::Optional => &manifest.optional_dependencies,
    }
}

fn dependencies_mut(manifest: &mut PackageJson, section: DepType) -> &mut BTreeMap<String, String> {
    match section {
        DepType::Production => &mut manifest.dependencies,
        DepType::Dev => &mut manifest.dev_dependencies,
        DepType::Optional => &mut manifest.optional_dependencies,
    }
}

/// Where `add` saves a package.
#[derive(Clone, Debug)]
pub struct Placement {
    section: Option<DepType>,
    own_peer: OwnPeer,
}

/// What happens to the package's range in `peerDependencies`, which is what the project asks
/// of its own dependents.
#[derive(Clone, Debug)]
enum OwnPeer {
    Saved,
    /// Beside a dev dependency npm moves it only where the new range has nothing in common
    /// with this one.
    MovesFrom(String),
    Stays,
}

/// See [`crate::commands::install::InstallOptions::placements`].
pub type Placements = BTreeMap<String, BTreeMap<String, Placement>>;

impl Placement {
    /// A `--save-*` flag names the section. Without one a dependency stays where
    /// the project has it, and a new one goes to `dependencies`.
    fn of(manifest: &PackageJson, name: &str, opts: &AddManifestOptions) -> Self {
        let section = section_of(manifest, name);
        if opts.save_peer {
            // pnpm saves a dev dependency too, for the project itself.
            let dev = opts.convention != AddConvention::Npm || section == Some(DepType::Dev);
            return Self {
                section: dev.then_some(DepType::Dev),
                own_peer: OwnPeer::Saved,
            };
        }
        let flagged = if opts.save_dev {
            Some(DepType::Dev)
        } else if opts.save_optional {
            Some(DepType::Optional)
        } else {
            opts.save_prod.then_some(DepType::Production)
        };
        if flagged.is_some() {
            return Self {
                section: flagged,
                own_peer: OwnPeer::Stays,
            };
        }
        let peer = manifest.peer_dependencies.get(name);
        let own_peer = match (peer, section) {
            (Some(_), None) => OwnPeer::Saved,
            (Some(range), Some(DepType::Dev)) if opts.convention == AddConvention::Npm => {
                OwnPeer::MovesFrom(range.clone())
            }
            _ => OwnPeer::Stays,
        };
        Self {
            section: section.or(peer.is_none().then_some(DepType::Production)),
            own_peer,
        }
    }

    /// Save `name` as `specifier` there, and drop it from the other sections.
    fn save(&self, manifest: &mut PackageJson, name: &str, specifier: String) {
        if let Some(range) = self.own_peer(&specifier) {
            let peers = &mut manifest.peer_dependencies;
            peers.insert(name.to_string(), range.to_string());
        }
        manifest.dependencies.remove(name);
        manifest.dev_dependencies.remove(name);
        manifest.optional_dependencies.remove(name);
        if let Some(section) = self.section {
            let dependencies = dependencies_mut(manifest, section);
            dependencies.insert(name.to_string(), specifier);
        }
    }

    /// Save `name` as `new` where it was saved as `old`, but for what was edited since.
    pub(super) fn correct(&self, manifest: &mut PackageJson, name: &str, old: &str, new: &str) {
        let replace = |ranges: &mut BTreeMap<String, String>, old: &str, new: &str| {
            if let Some(range) = ranges.get_mut(name).filter(|range| *range == old) {
                new.clone_into(range);
            }
        };
        if let Some(section) = self.section {
            replace(dependencies_mut(manifest, section), old, new);
        }
        if let Some((old, new)) = self.own_peer(old).zip(self.own_peer(new)) {
            replace(&mut manifest.peer_dependencies, old, new);
        }
    }

    /// What `peerDependencies` gets where `specifier` is saved.
    fn own_peer<'a>(&'a self, specifier: &'a str) -> Option<&'a str> {
        let range = |spec: &str| aube_semver::parse_range(spec).ok();
        match &self.own_peer {
            OwnPeer::Saved => Some(specifier),
            OwnPeer::MovesFrom(declared) => {
                let ranges = range(specifier).zip(range(declared));
                let still_holds = ranges.is_some_and(|(new, old)| new.intersects(&old));
                Some(if still_holds { declared } else { specifier })
            }
            OwnPeer::Stays => None,
        }
    }
}

/// Save `name` as `specifier` where it belongs, and say where that is.
pub(super) fn place(
    manifest: &mut PackageJson,
    name: &str,
    specifier: String,
    opts: &AddManifestOptions,
) -> Placement {
    let placement = Placement::of(manifest, name, opts);
    placement.save(manifest, name, specifier);
    placement
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::CatalogMap;
    use AddConvention::{Npm, Pnpm};
    use aube_settings::resolved::CatalogMode;

    fn manifest(sections: &str) -> PackageJson {
        let mut manifest = PackageJson::default();
        for section in sections.chars() {
            let dependencies = match section {
                'd' => &mut manifest.dependencies,
                'D' => &mut manifest.dev_dependencies,
                'O' => &mut manifest.optional_dependencies,
                _ => &mut manifest.peer_dependencies,
            };
            dependencies.insert("x".to_string(), "^2.0.0".to_string());
        }
        manifest
    }

    fn options(flag: &str, convention: AddConvention) -> AddManifestOptions {
        AddManifestOptions {
            save_dev: flag == "D",
            save_optional: flag == "O",
            save_peer: flag == "P",
            save_prod: flag == "d",
            convention,
            ..AddManifestOptions::for_test()
        }
    }

    fn request(manifest: &PackageJson, typed: &str, opts: &AddManifestOptions) -> Request {
        let project = Project {
            manifest,
            catalogs: &CatalogSaving::for_test(CatalogMode::Manual, None, CatalogMap::new()),
            named_registries: &NamedRegistries::default(),
            links_directories: true,
            members: None,
        };
        Request::new(&project, typed, opts).unwrap()
    }

    #[test]
    fn npm_goes_by_the_range_of_the_section_it_saves_to() {
        for (had, flag, looked_up) in [
            ("D", "", "x@^2.0.0"),
            ("P", "", "x@^2.0.0"),
            ("d", "D", "x"),
            ("P", "D", "x"),
            ("D", "d", "x"),
            ("O", "d", "x@^2.0.0"),
        ] {
            let request = request(&manifest(had), "x", &options(flag, Npm));
            assert_eq!(request.text, looked_up, "{had:?}, flag {flag:?}");
        }
    }

    #[test]
    fn a_name_is_checked_for_the_projects_that_do_not_have_it() {
        let root = tempfile::tempdir().unwrap();
        let dirs = ["has", "lacks"].map(|name| root.path().join(name));
        for (dir, manifest) in [
            (&dirs[0], r#"{ "dependencies": { "y": "npm:x@~2.0.0" } }"#),
            (&dirs[1], "{}"),
        ] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("package.json"), manifest).unwrap();
        }
        let checked = |dirs: &[std::path::PathBuf], typed: &str, convention| {
            new_to_some(
                dirs.iter().map(|dir| dir.as_path()),
                &[typed.to_string()],
                &options("", convention),
            )
            .unwrap()
        };
        assert!(checked(&dirs[..1], "y", Pnpm).is_empty());
        assert_eq!(checked(&dirs, "y", Pnpm), ["y"]);
        assert_eq!(checked(&dirs[..1], "y@npm:x@3", Pnpm), ["y@npm:x@3"]);
        // npm looks the alias up again, as the package it stands for.
        assert_eq!(checked(&dirs[..1], "y", Npm), ["y@npm:x@~2.0.0"]);
    }

    /// Measured with `add x@^3.0.0` on npm 11.20, pnpm 10.34, 11.29 and 12.30 and
    /// Bun 1.4. The sections are d(ependencies), D(ev), O(ptional) and P(eer).
    #[test]
    fn a_dependency_stays_in_its_section_unless_a_flag_names_another() {
        for (convention, had, flag, saved, stale) in [
            (Pnpm, "", "", "d", ""),
            (Pnpm, "d", "", "d", ""),
            (Pnpm, "D", "", "D", ""),
            (Pnpm, "O", "", "O", ""),
            (Pnpm, "P", "", "P", ""),
            (Pnpm, "dP", "", "d", "P"),
            (Pnpm, "DP", "", "D", "P"),
            (Npm, "DP", "", "DP", ""),
            (Npm, "OP", "", "O", "P"),
            (Pnpm, "dD", "", "d", ""),
            (Pnpm, "d", "D", "D", ""),
            (Pnpm, "P", "D", "D", "P"),
            (Pnpm, "D", "O", "O", ""),
            (Pnpm, "D", "P", "DP", ""),
            (Pnpm, "d", "P", "DP", ""),
            (Npm, "", "P", "P", ""),
            (Npm, "d", "P", "P", ""),
            (Npm, "D", "P", "DP", ""),
            (Pnpm, "D", "d", "d", ""),
            (Pnpm, "OP", "d", "d", "P"),
        ] {
            let mut manifest = manifest(had);
            let opts = options(flag, convention);
            place(&mut manifest, "x", "^3.0.0".to_string(), &opts);
            for (section, dependencies) in [
                ('d', &manifest.dependencies),
                ('D', &manifest.dev_dependencies),
                ('O', &manifest.optional_dependencies),
                ('P', &manifest.peer_dependencies),
            ] {
                let expected = match () {
                    () if saved.contains(section) => Some("^3.0.0"),
                    () if stale.contains(section) => Some("^2.0.0"),
                    () => None,
                };
                let found = dependencies.get("x").map(String::as_str);
                assert_eq!(
                    found, expected,
                    "{convention:?}, {had:?}, flag {flag:?}, {section}"
                );
            }
        }
    }

    /// npm's `updateNodes`, in arborist's `reify.js`.
    #[test]
    fn npm_moves_a_dev_dependencys_peer_range_only_where_the_new_one_left_it() {
        for (declared, flag, saved, peer) in [
            (">=1.0.0", "", "^2.1.0", ">=1.0.0"),
            ("^1.0.0 || ^2.0.0", "", "^2.1.0", "^1.0.0 || ^2.0.0"),
            ("^1.0.0", "", "^2.1.0", "^2.1.0"),
            (">=1.0.0", "", "file:../x", "file:../x"),
            (">=1.0.0", "P", "^2.1.0", "^2.1.0"),
        ] {
            let mut manifest = manifest("DP");
            let peers = &mut manifest.peer_dependencies;
            peers.insert("x".to_string(), declared.to_string());
            place(&mut manifest, "x", saved.to_string(), &options(flag, Npm));
            assert_eq!(manifest.dev_dependencies["x"], saved, "{declared}");
            assert_eq!(manifest.peer_dependencies["x"], peer, "{declared}");
        }
    }
}
