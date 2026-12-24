//! What `blockExoticSubdeps` makes of a lockfile that an install takes as it is. The
//! resolve that writes one goes by what each package declares, and no lockfile has that.

use crate::local_source::{edge_names_a_source, is_folder_or_script};
use crate::package_ext::package_selector_matches;
use crate::{Error, ExoticSubdepDetails, PackageExtension};
use aube_lockfile::pnpm::linked_dir;
use aube_lockfile::{LockedPackage, LockfileGraph};
use aube_manifest::PackageJson;
use aube_util::overrides::target_name;
use aube_util::url::without_login;
use std::collections::BTreeSet;

/// Refuse a lockfile in which a package that isn't on this disk depends on an archive, a
/// repository, or a folder that belongs to none of `projects`. This is what
/// `blockExoticSubdeps` keeps a resolve from writing, unless an override asks for it.
///
/// A lockfile doesn't say who asked for a link. One to a project passes, as in pnpm, and
/// so does one that `extensions` or a pnpmfile can have added. `trusted` is
/// `trustLockfile`, which pnpm goes by only for what is downloaded.
pub fn refuse_locked_exotic_subdeps(
    graph: &LockfileGraph,
    projects: &[(String, PackageJson)],
    extensions: &[PackageExtension],
    trusted: bool,
) -> Result<(), Error> {
    let overridden: BTreeSet<String> = graph
        .overrides
        .keys()
        .filter_map(|key| target_name(key))
        .collect();
    let is_project = |dir: &str| {
        let mut projects = projects.iter();
        projects
            .any(|(importer, manifest)| importer == dir || linked_dir(importer, manifest) == dir)
    };
    let is_extended = |package: &LockedPackage, name: &String| {
        extensions.iter().any(|extension| {
            let mut added = [&extension.dependencies, &extension.optional_dependencies].into_iter();
            added.any(|added| added.contains_key(name))
                && package_selector_matches(
                    &extension.selector,
                    package.registry_name(),
                    &package.version,
                )
        })
    };
    for package in graph.packages.values() {
        if is_folder_or_script(package) {
            continue;
        }
        let is_local_archive =
            (package.local_source.as_ref()).is_some_and(|it| it.path().is_some());
        for (name, edge) in &package.dependencies {
            if !edge_names_a_source(edge)
                || package.peer_dependencies.contains_key(name)
                || overridden.contains(name)
            {
                continue;
            }
            let target = graph.edge_target(name, edge);
            let Some(source) = target.and_then(|key| graph.packages[&key].local_source.as_ref())
            else {
                continue;
            };
            let is_allowed = match source.path() {
                None => trusted,
                Some(_) => {
                    is_local_archive
                        || is_project(&source.path_posix())
                        || graph.pnpmfile_checksum.is_some()
                        || is_extended(package, name)
                }
            };
            if !is_allowed {
                return Err(Error::BlockedExoticSubdep(Box::new(ExoticSubdepDetails {
                    name: name.clone(),
                    spec: without_login(&source.pnpm_specifier()).into_owned(),
                    parent: package.spec_key(),
                    ancestors: Vec::new(),
                    importer: String::new(),
                })));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCHIVE: &str = "https://example.com/ui.tgz";
    const REPOSITORY: &str =
        "https://codeload.github.com/acme/ui/tar.gz/4ff48cec099f0514c3e9bbca18706c9c21122bfb";

    /// `tool`, from the registry or from `from`, locked with `ui` at `to`, and `more` at
    /// the top of the lockfile.
    fn check(from: &str, to: &str, more: &str, extended: &str, trusted: bool) -> Option<String> {
        let entry = |key: &str| match key.starts_with("http") {
            true => format!(
                "  ui@{key}:\n    resolution: {{integrity: sha512-ui, tarball: {key}}}\n    version: 1.0.0\n"
            ),
            false => format!(
                "  ui@{key}:\n    resolution: {{directory: {}, type: directory}}\n",
                key.trim_start_matches("file:")
            ),
        };
        let (packages, snapshot) = match to.starts_with("link:") {
            true => (String::new(), String::new()),
            false => (entry(to), format!("  ui@{to}: {{}}\n")),
        };
        let resolution = match from {
            "1.0.0" => "{integrity: sha512-tool}".to_string(),
            archive if archive.ends_with(".tgz") => {
                format!("{{integrity: sha512-tool, tarball: {archive}}}")
            }
            folder => format!(
                "{{directory: {}, type: directory}}",
                &folder["file:".len()..]
            ),
        };
        let lockfile = format!(
            "lockfileVersion: '9.0'\n\n{more}\
             importers:\n\n  .:\n    dependencies:\n      tool:\n        \
             specifier: {from}\n        version: {from}\n\n  packages/ui: {{}}\n\n\
             packages:\n\n  tool@{from}:\n    resolution: {resolution}\n{packages}\n\
             snapshots:\n\n  tool@{from}:\n    dependencies:\n      ui: {to}\n{snapshot}"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pnpm-lock.yaml");
        std::fs::write(&path, &lockfile).unwrap();
        let graph = aube_lockfile::pnpm::parse(&path).expect(&lockfile);
        let projects = [("packages/ui".to_string(), PackageJson::default())];
        let extension = PackageExtension {
            selector: "tool@1".to_string(),
            dependencies: [(extended.to_string(), "link:vendored".to_string())].into(),
            ..Default::default()
        };
        match refuse_locked_exotic_subdeps(&graph, &projects, &[extension], trusted) {
            Ok(()) => None,
            Err(Error::BlockedExoticSubdep(details)) => Some(details.spec),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn only_what_the_project_can_have_asked_for_passes() {
        let hook = "pnpmfileChecksum: sha256-1\n\n";
        let overrides = "overrides:\n  tool>ui: link:vendored\n\n";
        let another = "overrides:\n  other: link:vendored\n\n";
        for (to, more, extended, trusted, passes) in [
            ("link:packages/ui", "", "", false, true),
            ("link:vendored", "", "", false, false),
            ("link:vendored", "", "", true, false),
            ("link:vendored", hook, "", false, true),
            ("link:vendored", "", "ui", false, true),
            ("link:vendored", "", "other", false, false),
            ("link:vendored", overrides, "", false, true),
            ("link:vendored", another, "", false, false),
            ("file:vendored", "", "", false, false),
            ("file:packages/ui", "", "", false, true),
            (ARCHIVE, "", "", false, false),
            (ARCHIVE, "", "", true, true),
            (ARCHIVE, hook, "", false, false),
            (ARCHIVE, "", "ui", false, false),
            (ARCHIVE, overrides, "", false, true),
            (REPOSITORY, "", "", false, false),
        ] {
            let refused = check("1.0.0", to, more, extended, trusted);
            let case = format!("{to}, {more:?}, {extended:?}, {trusted}");
            assert_eq!(refused, (!passes).then(|| to.to_string()), "{case}");
        }
    }

    /// What a folder of this disk depends on is the project's own doing. An archive there
    /// may bring folders, and nothing to download.
    #[test]
    fn a_package_on_this_disk_may_have_more() {
        let archive = "https://example.com/tool.tgz";
        for (from, to, passes) in [
            ("file:tool", "link:vendored", true),
            ("file:tool", ARCHIVE, true),
            ("file:tool.tgz", "link:vendored", true),
            ("file:tool.tgz", ARCHIVE, false),
            (archive, "link:vendored", false),
            (archive, ARCHIVE, false),
        ] {
            let refused = check(from, to, "", "", false);
            assert_eq!(refused, (!passes).then(|| to.to_string()), "{from}, {to}");
        }
    }
}
