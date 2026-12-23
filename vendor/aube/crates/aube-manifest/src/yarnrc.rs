//! The `packageExtensions` in a Yarn project's `.yarnrc.yml`, which its lockfile is
//! read with.

use std::collections::BTreeMap;
use std::path::Path;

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

/// The `packageExtensions` in effect at `dir`, by selector. Yarn merges the settings
/// of every folder above the project into its own, whose entry for a selector wins.
pub fn yarn_package_extensions(dir: &Path) -> BTreeMap<String, YarnPackageExtension> {
    #[derive(Default, serde::Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct Extensions {
        package_extensions: BTreeMap<String, YarnPackageExtension>,
    }
    let read = |dir: &Path| -> Option<Extensions> {
        let path = dir.join(".yarnrc.yml");
        crate::parse_yaml(&path, std::fs::read_to_string(&path).ok()?).ok()
    };
    let mut dirs: Vec<&Path> = dir.ancestors().collect();
    dirs.reverse();
    dirs.into_iter()
        .filter_map(read)
        .flat_map(|read| read.package_extensions)
        .collect()
}
