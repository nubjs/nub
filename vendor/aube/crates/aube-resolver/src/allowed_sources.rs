//! npm's `allow-git`, `allow-remote`, `allow-file`, and `allow-directory`: whose
//! dependencies that aren't from a registry an install takes.

use crate::Error;
use aube_lockfile::{DirectDep, LocalSource, LockedPackage};
use aube_util::{Allow, AllowedSources, url::redact_url};
use std::collections::BTreeMap;
use std::path::Path;

/// Context attached to a `SourceNotAllowed` error.
#[derive(Debug, Clone)]
pub struct SourceNotAllowedDetails {
    /// Empty where `add` is given a source alone.
    pub name: String,
    /// Without a login.
    pub spec: String,
    /// The setting that refuses it, by npm's name.
    pub setting: &'static str,
    pub allow: Allow,
    /// Whether the project or a workspace member asks for it.
    pub by_project: bool,
    pub importer: String,
    pub ancestors: Vec<(String, String)>,
}

impl SourceNotAllowedDetails {
    /// Why `allowed` keeps `source` out, or `None` where it doesn't. A folder the project
    /// links is part of it, so what that depends on is `by_project` too, unlike in npm.
    pub(crate) fn of(
        allowed: &AllowedSources,
        source: &LocalSource,
        by_project: impl FnOnce() -> bool,
    ) -> Option<Self> {
        let (setting, allow) = match source {
            LocalSource::Git(_) => ("allow-git", allowed.git),
            LocalSource::RemoteTarball(archive) if archive.git_hosted => ("allow-git", allowed.git),
            LocalSource::RemoteTarball(_) => ("allow-remote", allowed.remote),
            LocalSource::Tarball(_) => ("allow-file", allowed.file),
            LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_) => {
                ("allow-directory", allowed.directory)
            }
            // npm has no such dependency.
            LocalSource::Exec(_) => return None,
        };
        if allow == Allow::All {
            return None;
        }
        let by_project = by_project();
        (allow == Allow::None || !by_project).then(|| Self {
            name: String::new(),
            spec: redact_url(&source.pnpm_specifier()),
            setting,
            allow,
            by_project,
            importer: String::new(),
            ancestors: Vec::new(),
        })
    }

    /// [`Self::of`] for a package of a lockfile. npm links a folder it has locked
    /// without asking, because nothing is fetched.
    pub(crate) fn of_locked(
        allowed: &AllowedSources,
        source: &LocalSource,
        by_project: impl FnOnce() -> bool,
    ) -> Option<Self> {
        let is_folder = matches!(
            source,
            LocalSource::Directory(_) | LocalSource::Link(_) | LocalSource::Portal(_)
        );
        (!is_folder)
            .then(|| Self::of(allowed, source, by_project))
            .flatten()
    }

    pub(crate) fn package(&self) -> String {
        match self.name.as_str() {
            "" => self.spec.clone(),
            name => format!("{name}@{}", self.spec),
        }
    }
}

/// Whether a project depends on the package at `key` itself.
pub(crate) fn is_direct(importers: &BTreeMap<String, Vec<DirectDep>>, key: &str) -> bool {
    let mut direct = importers.values().flatten();
    direct.any(|dep| dep.dep_path == key)
}

/// Refuse `spec` as a new dependency of the project at `dir`.
pub fn refuse_new_source(allowed: &AllowedSources, spec: &str, dir: &Path) -> Result<(), Error> {
    let source = LocalSource::parse(spec, dir);
    match source.and_then(|source| SourceNotAllowedDetails::of(allowed, &source, || true)) {
        Some(refused) => Err(Error::SourceNotAllowed(Box::new(SourceNotAllowedDetails {
            spec: redact_url(spec),
            ..refused
        }))),
        None => Ok(()),
    }
}

/// Refuse to fetch those of a lockfile's `packages` that `allowed` keeps out.
/// [`crate::platform::filter_graph`] has left out what was optional.
pub fn refuse_locked_sources(
    packages: &BTreeMap<String, LockedPackage>,
    importers: &BTreeMap<String, Vec<DirectDep>>,
    allowed: &AllowedSources,
) -> Result<(), Error> {
    if *allowed == AllowedSources::default() {
        return Ok(());
    }
    for (key, package) in packages {
        let Some(source) = &package.local_source else {
            continue;
        };
        let by_project = || is_direct(importers, key);
        if let Some(refused) = SourceNotAllowedDetails::of_locked(allowed, source, by_project) {
            return Err(Error::SourceNotAllowed(Box::new(SourceNotAllowedDetails {
                name: package.name.clone(),
                ..refused
            })));
        }
    }
    Ok(())
}
