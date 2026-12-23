//! Whether `add` and `update` save a dependency in a catalog of the workspace.
//!
//! This is pnpm 12's rule. pnpm 10 and 11 differ in rare cases, where they
//! rewrite an entry that other projects read to fit the one being added to.

use super::catalog_discovery::CatalogMap;
use super::catalogs::{CatalogEdit, apply_catalog_edits, resolve_catalog_write_target};
use super::specifier;
use aube_settings::resolved::CatalogMode;
use aube_util::AddConvention;
use aube_util::pkg::catalog_name;
use miette::miette;
use std::path::Path;

/// The catalogs of a workspace, and what the settings and flags ask to be saved
/// in them.
pub(crate) struct CatalogSaving {
    pub(crate) mode: CatalogMode,
    /// `--save-catalog`, `--save-catalog-name` or `saveCatalogName`. It asks for
    /// a catalog by itself, also where the mode is `manual`.
    target: Option<String>,
    /// Whether a package named without a version takes the entry that lists it,
    /// also where nothing asks for a catalog. Not in Bun, which only reads them.
    takes_listed: bool,
    catalogs: CatalogMap,
    /// Entries added or moved, which nothing has written yet.
    edits: Vec<CatalogEdit>,
}

/// A dependency about to be saved.
pub(crate) struct ToSave<'a> {
    /// Its name in `package.json`.
    pub(crate) name: &'a str,
    /// The version, range or tag in the command.
    pub(crate) asked: Option<&'a str>,
    /// What `package.json` has for it.
    pub(crate) declared: Option<&'a str>,
}

/// How `package.json` refers to `catalog`.
pub(crate) fn reference(catalog: &str) -> String {
    match catalog {
        "default" => "catalog:".to_string(),
        named => format!("catalog:{named}"),
    }
}

impl CatalogSaving {
    /// `flag` is the catalog the command names. The settings are pnpm's, so they
    /// count where dependencies are saved its way, but not in a global install,
    /// which has no workspace.
    pub(crate) fn load(
        cwd: &Path,
        flag: Option<&str>,
        setting_overrides: &[(String, String)],
        convention: AddConvention,
    ) -> miette::Result<Self> {
        let is_pnpm = convention == AddConvention::Pnpm;
        let (mode, target) = if is_pnpm && !super::global::is_global_install_dir(cwd) {
            super::with_settings_ctx_and_cli(cwd, setting_overrides, |ctx| {
                (
                    aube_settings::resolved::catalog_mode(ctx),
                    aube_settings::resolved::save_catalog_name(ctx),
                )
            })
        } else {
            (CatalogMode::Manual, None)
        };
        Ok(Self {
            mode,
            target: flag.map(String::from).or(target),
            takes_listed: is_pnpm,
            catalogs: super::load_workspace_catalogs(cwd)?,
            edits: Vec::new(),
        })
    }

    pub(crate) fn entry(&self, catalog: &str, name: &str) -> Option<&String> {
        self.catalogs.get(catalog)?.get(name)
    }

    /// The catalog a dependency refers to whichever version its entry installs:
    /// the command asks for the catalog, or for no version of a listed package.
    pub(crate) fn listed<'a>(&'a self, dependency: &ToSave<'a>) -> miette::Result<Option<&'a str>> {
        let name = dependency.name;
        let lists = |catalog| self.entry(catalog, name).is_some();
        let takes_listed = self.takes_listed || self.target.is_some();
        match dependency.asked.or(dependency.declared) {
            Some(wanted) => match catalog_name(wanted) {
                Some(catalog) if !lists(catalog) => Err(miette!(
                    code = aube_codes::errors::ERR_AUBE_UNKNOWN_CATALOG_ENTRY,
                    "catalog `{catalog}` has no entry for `{name}`"
                )),
                catalog => Ok(catalog),
            },
            None => Ok(Some(self.catalog(dependency)).filter(|c| takes_listed && lists(c))),
        }
    }

    /// What `package.json` gets for a dependency it would have as `direct`: that,
    /// or a reference to the catalog it is saved in. An entry this adds or moves
    /// counts for the dependencies after it, and waits for [`Self::write`].
    pub(crate) fn save(&mut self, dependency: &ToSave, direct: String) -> miette::Result<String> {
        if let Some(catalog) = self.listed(dependency)? {
            return Ok(reference(catalog));
        }
        let asks = self.target.is_some() || !matches!(self.mode, CatalogMode::Manual);
        if !asks || stays_out_of_catalogs(&direct) {
            return Ok(direct);
        }
        let name = dependency.name;
        let catalog = self.catalog(dependency).to_string();
        let edit = match self.entry(&catalog, name) {
            None => Some(direct),
            Some(entry) if *entry == direct || dependency.asked == Some(entry) => None,
            // The entry moves to a version it admits, and the projects that use it
            // move along.
            Some(entry) if specifier::admits(entry, &direct) => specifier::operator(entry)
                .map(|operator| format!("{operator}{direct}"))
                .filter(|moved| moved != entry),
            Some(_) => return self.mismatch(&catalog, name, direct),
        };
        if let Some(range) = edit {
            let entries = self.catalogs.entry(catalog.clone()).or_default();
            entries.insert(name.to_string(), range.clone());
            self.edits.push(CatalogEdit {
                catalog: catalog.clone(),
                package: name.to_string(),
                range,
            });
        }
        Ok(reference(&catalog))
    }

    /// `direct` for a dependency whose catalog has something else, unless the mode
    /// is `strict`.
    pub(crate) fn mismatch(
        &self,
        catalog: &str,
        name: &str,
        direct: String,
    ) -> miette::Result<String> {
        let entry = self.entry(catalog, name).map_or("", String::as_str);
        match self.mode {
            CatalogMode::Manual => {}
            CatalogMode::Prefer => tracing::warn!(
                "{name} is saved as {direct}, because the {catalog} catalog has {entry}"
            ),
            CatalogMode::Strict => {
                return Err(miette!(
                    help = "change the entry, or set `catalogMode` to `prefer`",
                    "{name}@{direct} does not match the {catalog} catalog, which has {entry}"
                ));
            }
        }
        Ok(direct)
    }

    /// The catalog a dependency belongs to: the one it refers to, or the target.
    pub(crate) fn catalog<'a>(&'a self, dependency: &ToSave<'a>) -> &'a str {
        dependency
            .declared
            .and_then(catalog_name)
            .or(self.target.as_deref())
            .unwrap_or("default")
    }

    /// Runs `write_manifests`, whose references need the entries, and then writes
    /// those. Where they can't go, nothing is written.
    pub(crate) fn write<T>(
        &self,
        cwd: &Path,
        write_manifests: impl FnOnce() -> miette::Result<T>,
    ) -> miette::Result<T> {
        if self.edits.is_empty() {
            return write_manifests();
        }
        let target = resolve_catalog_write_target(cwd)?;
        let written = write_manifests()?;
        apply_catalog_edits(&target, &self.edits)?;
        Ok(written)
    }
}

/// Whether a specifier can't be a catalog entry, which would read a path from the
/// workspace root.
fn stays_out_of_catalogs(specifier: &str) -> bool {
    [
        "file:",
        "link:",
        "portal:",
        "exec:",
        "workspace:",
        "catalog:",
    ]
    .iter()
    .any(|protocol| specifier.starts_with(protocol))
}

#[cfg(test)]
impl CatalogSaving {
    pub(crate) fn for_test(mode: CatalogMode, target: Option<&str>, catalogs: CatalogMap) -> Self {
        Self {
            mode,
            target: target.map(String::from),
            takes_listed: true,
            catalogs,
            edits: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CatalogMode::{Manual, Prefer, Strict};

    fn catalogs(entries: &[(&str, &str)]) -> CatalogMap {
        let mut catalogs = CatalogMap::new();
        for (catalog, entry) in entries {
            catalogs
                .entry(catalog.to_string())
                .or_default()
                .insert("x".to_string(), entry.to_string());
        }
        catalogs
    }

    /// `direct`, `<catalog>`, `<catalog>=<entry written>` or `error`.
    fn saved(
        (mode, target): (CatalogMode, Option<&str>),
        entries: &[(&str, &str)],
        (asked, declared): (Option<&str>, Option<&str>),
        direct: &str,
    ) -> String {
        let mut saving = CatalogSaving::for_test(mode, target, catalogs(entries));
        let dependency = ToSave {
            name: "x",
            asked,
            declared,
        };
        let Ok(specifier) = saving.save(&dependency, direct.to_string()) else {
            return "error".to_string();
        };
        match catalog_name(&specifier) {
            None => "direct".to_string(),
            Some(catalog) => match saving.edits.first() {
                Some(edit) => format!("{catalog}={}", edit.range),
                None => catalog.to_string(),
            },
        }
    }

    /// Measured with `add x`, `add x@<asked>` and `update x@<asked>` on pnpm 12.30.
    #[test]
    fn a_dependency_goes_to_a_catalog_as_in_pnpm() {
        let front = Some("front");
        let entry = |range| [("default", range)];
        for (settings, entries, dependency, direct, want) in [
            // In no catalog yet.
            ((Manual, None), &[][..], (None, None), "^3.0.1", "direct"),
            (
                (Strict, None),
                &[],
                (None, None),
                "^3.0.1",
                "default=^3.0.1",
            ),
            (
                (Prefer, None),
                &[],
                (Some("3.0.0"), None),
                "3.0.0",
                "default=3.0.0",
            ),
            (
                (Strict, None),
                &[],
                (None, Some("^2.0.0")),
                "^2.0.0",
                "default=^2.0.0",
            ),
            ((Manual, front), &[], (None, None), "^3.0.1", "front=^3.0.1"),
            (
                (Strict, None),
                &[],
                (None, None),
                "npm:y@^3.0.1",
                "default=npm:y@^3.0.1",
            ),
            (
                (Strict, None),
                &[],
                (Some("file:./x"), None),
                "file:./x",
                "direct",
            ),
            // Listed, and the command names no version.
            (
                (Manual, None),
                &entry("^2.0.0"),
                (None, None),
                "^3.0.1",
                "default",
            ),
            (
                (Manual, None),
                &entry("^2.0.0"),
                (None, Some("catalog:")),
                "^3.0.1",
                "default",
            ),
            (
                (Manual, None),
                &entry("^3.0.0"),
                (None, Some("^2.0.0")),
                "^2.0.0",
                "direct",
            ),
            (
                (Manual, front),
                &entry("^3.0.0"),
                (None, None),
                "^3.0.1",
                "front=^3.0.1",
            ),
            (
                (Manual, None),
                &[("front", "^3.0.0")],
                (None, None),
                "^3.0.1",
                "direct",
            ),
            // Listed, and a version is named or declared.
            (
                (Manual, None),
                &entry("^3.0.0"),
                (Some("3.0.0"), None),
                "3.0.0",
                "direct",
            ),
            (
                (Manual, None),
                &entry("^3.0.0"),
                (Some("3.0.0"), Some("catalog:")),
                "3.0.0",
                "direct",
            ),
            (
                (Strict, None),
                &entry("^3.0.0"),
                (Some("3.0.0"), None),
                "3.0.0",
                "default",
            ),
            (
                (Strict, None),
                &entry("^3.0.0"),
                (Some("3.0.1"), None),
                "3.0.1",
                "default=^3.0.1",
            ),
            (
                (Strict, None),
                &entry(">=3 <4"),
                (Some("3.0.1"), None),
                "3.0.1",
                "default",
            ),
            (
                (Strict, None),
                &entry("^3.0.0"),
                (Some("^3.0.0"), None),
                "^3.0.1",
                "default",
            ),
            (
                (Strict, None),
                &entry("^3.0.0"),
                (Some("latest"), None),
                "^3.0.1",
                "error",
            ),
            (
                (Prefer, None),
                &entry("^3.0.0"),
                (Some("latest"), None),
                "^3.0.1",
                "direct",
            ),
            (
                (Strict, None),
                &entry("^3.0.0"),
                (None, Some("^2.0.0")),
                "^2.0.0",
                "error",
            ),
            (
                (Prefer, None),
                &entry("^3.0.0"),
                (None, Some("^2.0.0")),
                "^2.0.0",
                "direct",
            ),
            (
                (Strict, None),
                &entry("latest"),
                (Some("latest"), None),
                "^3.0.1",
                "default",
            ),
            // The command names a catalog, or the dependency has one.
            (
                (Manual, None),
                &[("front", "^2.0.0")],
                (Some("catalog:front"), None),
                "",
                "front",
            ),
            (
                (Manual, None),
                &entry("^2.0.0"),
                (Some("catalog:front"), None),
                "",
                "error",
            ),
            (
                (Strict, None),
                &[],
                (None, Some("catalog:")),
                "^3.0.1",
                "error",
            ),
            (
                (Strict, None),
                &[("front", "^3.0.0")],
                (Some("3.0.0"), Some("catalog:front")),
                "3.0.0",
                "front",
            ),
        ] {
            let (asked, declared) = dependency;
            assert_eq!(
                saved(settings, entries, dependency, direct),
                want,
                "{settings:?}, catalogs {entries:?}, x@{asked:?}, declared {declared:?}"
            );
        }
    }

    #[test]
    fn bun_takes_a_catalog_only_when_the_command_names_it() {
        let mut saving = CatalogSaving {
            takes_listed: false,
            ..CatalogSaving::for_test(Manual, None, catalogs(&[("default", "^2.0.0")]))
        };
        let mut saved = |asked| {
            let dependency = ToSave {
                name: "x",
                asked,
                declared: None,
            };
            saving.save(&dependency, "^3.0.1".to_string()).unwrap()
        };
        assert_eq!(saved(None), "^3.0.1");
        assert_eq!(saved(Some("catalog:")), "catalog:");

        saving.target = Some("default".to_string());
        let dependency = ToSave {
            name: "x",
            asked: None,
            declared: None,
        };
        assert_eq!(saving.save(&dependency, String::new()).unwrap(), "catalog:");
    }
}
