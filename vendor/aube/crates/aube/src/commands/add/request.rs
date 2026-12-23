//! What a package named on the command line asks of the project it is added to,
//! which may have the dependency already.

use super::manifest::AddManifestOptions;
use super::spec::{ParsedPkgSpec, parse_pkg_spec};
use crate::commands::specifier;
use aube_lockfile::DepType;
use aube_manifest::PackageJson;
use aube_util::AddConvention;
use std::path::Path;

/// One package of the command, as one project takes it.
pub(super) struct Request {
    /// The spec to look up: the one typed, or `<name>@<what the project declares>`.
    pub(super) text: String,
    pub(super) spec: ParsedPkgSpec,
    /// What `package.json` declares, for a dependency that stays as it is.
    pub(super) kept: Option<String>,
    /// The range the project declares for this package.
    pub(super) declared: Option<String>,
    /// Whether the range is the one the rest of the workspace declares.
    pub(super) agreed: bool,
}

impl Request {
    pub(super) fn new(
        manifest: &PackageJson,
        typed: &str,
        opts: &AddManifestOptions,
    ) -> miette::Result<Self> {
        let mut request = Self {
            text: typed.to_string(),
            spec: parse_pkg_spec(typed)?,
            kept: None,
            declared: None,
            agreed: false,
        };
        let key = request.key().to_string();
        let declared = match opts.convention {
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
        };
        let Some(declared) = declared else {
            return Ok(request);
        };
        let from_registry = is_from_registry(declared);
        let range = specifier::range_of(declared);
        if typed == key {
            if opts.convention == AddConvention::Pnpm || !from_registry {
                request.kept = Some(declared.clone());
            }
            // An empty range asks for what the name alone does.
            if from_registry && !declared.is_empty() {
                request.text = format!("{key}@{declared}");
                request.spec = parse_pkg_spec(&request.text)?;
            }
        } else if aube_semver::parse_range(range).is_ok()
            && specifier::real_name(&key, declared) == request.spec.name
        {
            request.declared = Some(range.to_string());
        }
        Ok(request)
    }

    /// The name the package has in `package.json`.
    pub(super) fn key(&self) -> &str {
        self.spec.alias.as_deref().unwrap_or(&self.spec.name)
    }
}

/// Whether `specifier` is a version, range or tag, behind an `npm:` alias or
/// not. The others name a folder, a repository, a URL or a protocol.
pub(super) fn is_from_registry(specifier: &str) -> bool {
    !specifier::range_of(specifier).contains([':', '/'])
}

/// The specs in `packages` that some project of `dirs` doesn't have as it is, so
/// their names are worth a check.
pub(super) fn new_to_some<'a>(
    dirs: impl IntoIterator<Item = &'a Path>,
    packages: &[String],
    opts: &AddManifestOptions,
) -> miette::Result<Vec<String>> {
    let mut specs = Vec::new();
    for dir in dirs {
        let manifest = crate::commands::load_manifest(&dir.join("package.json"))?;
        for typed in packages {
            // A spec that doesn't parse fails when it is added.
            let Ok(request) = Request::new(&manifest, typed, opts) else {
                continue;
            };
            if request.kept.is_none() && !specs.contains(&request.text) {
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

fn dependencies(
    manifest: &PackageJson,
    section: DepType,
) -> &std::collections::BTreeMap<String, String> {
    match section {
        DepType::Production => &manifest.dependencies,
        DepType::Dev => &manifest.dev_dependencies,
        DepType::Optional => &manifest.optional_dependencies,
    }
}

/// Where `add` saves a package.
struct Placement {
    section: Option<DepType>,
    peer: bool,
}

impl Placement {
    /// A `--save-*` flag names the section. Without one a dependency stays where
    /// the project has it, and a new one goes to `dependencies`.
    fn of(manifest: &PackageJson, name: &str, opts: &AddManifestOptions) -> Self {
        // `--save-peer` saves a dev dependency too, as in pnpm, so that the
        // project itself installs the package.
        let flagged = if opts.save_dev || opts.save_peer {
            Some(DepType::Dev)
        } else if opts.save_optional {
            Some(DepType::Optional)
        } else {
            opts.save_prod.then_some(DepType::Production)
        };
        if flagged.is_some() {
            return Self {
                section: flagged,
                peer: opts.save_peer,
            };
        }
        let section = section_of(manifest, name);
        let is_peer = manifest.peer_dependencies.contains_key(name);
        let updates_peer = match section {
            None => true,
            // npm keeps a dev dependency and its peer range together.
            Some(DepType::Dev) => opts.convention == AddConvention::Npm,
            Some(_) => false,
        };
        Self {
            section: section.or((!is_peer).then_some(DepType::Production)),
            peer: is_peer && updates_peer,
        }
    }
}

/// Save `name` as `specifier` in the section it belongs to and drop it from the
/// others. An entry in `peerDependencies` stays: it is what the project asks of
/// its own dependents.
pub(super) fn place(
    manifest: &mut PackageJson,
    name: &str,
    specifier: String,
    opts: &AddManifestOptions,
) {
    let Placement { section, peer } = Placement::of(manifest, name, opts);
    if peer {
        manifest
            .peer_dependencies
            .insert(name.to_string(), specifier.clone());
    }
    let Some(section) = section else { return };
    manifest.dependencies.remove(name);
    manifest.dev_dependencies.remove(name);
    manifest.optional_dependencies.remove(name);
    match section {
        DepType::Production => &mut manifest.dependencies,
        DepType::Dev => &mut manifest.dev_dependencies,
        DepType::Optional => &mut manifest.optional_dependencies,
    }
    .insert(name.to_string(), specifier);
}

#[cfg(test)]
mod tests {
    use super::*;
    use AddConvention::{Npm, Pnpm};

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
            let request = Request::new(&manifest(had), "x", &options(flag, Npm)).unwrap();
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
}
