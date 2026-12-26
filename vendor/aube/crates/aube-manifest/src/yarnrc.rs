//! The `packageExtensions` in a Yarn project's `.yarnrc.yml`, which its lockfile is
//! read with.

use indexmap::IndexMap;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `packageExtensions` by selector, as written: the first to name a dependency wins.
pub type YarnPackageExtensions = IndexMap<String, YarnPackageExtension>;

/// What a `packageExtensions` entry adds to the packages its `name@range` selects.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct YarnPackageExtension {
    pub dependencies: BTreeMap<String, String>,
    pub peer_dependencies: BTreeMap<String, String>,
    pub peer_dependencies_meta: BTreeMap<String, YarnPeerMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct YarnPeerMeta {
    #[serde(default)]
    pub optional: bool,
}

/// Every `.yarnrc.yml` Yarn reads at `dir`, which are those of the folders above it
/// too, the project's own last.
pub fn yarnrc_paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = dir.ancestors().map(|it| it.join(".yarnrc.yml")).collect();
    paths.reverse();
    paths
}

/// The `packageExtensions` in effect at `dir`. The files are merged, and
/// the entry nearest to the project wins.
pub fn yarn_package_extensions(dir: &Path) -> YarnPackageExtensions {
    #[derive(Default, serde::Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Extensions {
        package_extensions: YarnPackageExtensions,
    }
    let read = |path: PathBuf| -> Option<Extensions> {
        crate::parse_yaml(&path, std::fs::read_to_string(&path).ok()?).ok()
    };
    yarnrc_paths(dir)
        .into_iter()
        .filter_map(read)
        .flat_map(|read| read.package_extensions)
        .collect()
}
