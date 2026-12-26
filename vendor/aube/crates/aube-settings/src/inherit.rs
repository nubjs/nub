//! Which settings of one project hold for an install that is not its own.

use crate::{SettingMeta, find};

/// An install that takes part of a project's configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heir {
    /// The throwaway project of a `dlx`, run from the project.
    Scratch,
    /// A project that stands alone below a workspace that doesn't list it. It has
    /// files, a layout and a lockfile of its own, but putting a folder outside the
    /// member list doesn't lift the workspace's safeguards.
    Enclosed,
}

/// What every heir takes, besides the registries and credentials: how to reach a
/// registry, and what may be installed from one. pnpm 11 draws the same line for its
/// `dlx` (`inheritDlxConfig` in its config reader). The list holds whichever file the
/// project keeps the setting in.
///
/// Every other setting describes the project's own install (its files, layout,
/// resolution, hooks), so a new setting stays out until it is added here. One
/// that names a project file does worse than nothing in a scratch project:
/// installing into the project's `virtualStoreDir` removes every package the
/// scratch project does not use.
const INHERITED: [&str; 46] = [
    // How to reach a registry.
    "fetchMinSpeedKiBps",
    "fetchRetries",
    "fetchRetryFactor",
    "fetchRetryMaxtimeout",
    "fetchRetryMintimeout",
    "fetchStallTimeout",
    "fetchTimeout",
    "fetchWarnTimeoutMs",
    "httpProxy",
    "httpsProxy",
    "localAddress",
    "maxsockets",
    "networkConcurrency",
    "noProxy",
    "packumentMaxBytes",
    "registrySupportsTimeField",
    "strictSsl",
    "tarballMaxBytes",
    // What may be installed, and what an installed package may run.
    "advisoryBloomCheck",
    "advisoryCheck",
    "advisoryCheckEveryInstall",
    "advisoryCheckOnInstall",
    "allowDirectory",
    "allowFile",
    "allowGit",
    "allowRemote",
    "before",
    "blockExoticSubdeps",
    "ignoreScripts",
    "jailBuildExclusions",
    "jailBuilds",
    "minReleaseAge",
    "minReleaseAgeExclude",
    "minimumReleaseAge",
    "minimumReleaseAgeExclude",
    "minimumReleaseAgeIgnoreMissingTime",
    "minimumReleaseAgeStrict",
    "paranoid",
    "securityScanner",
    "strictStoreIntegrity",
    "strictStorePkgContentCheck",
    "trustLockfile",
    "trustPolicy",
    "trustPolicyExclude",
    "trustPolicyIgnoreAfter",
    "verifyStoreIntegrity",
];

/// What only an [`Heir::Enclosed`] takes besides: who may build, which a `dlx` decides
/// by its own `--allow-build`, and what `add` asks about, which a `dlx` never runs.
const BUILDS_AND_ADDITIONS: [&str; 8] = [
    "allowBuilds",
    "allowedUnpopularPackages",
    "dangerouslyAllowAllBuilds",
    "defaultTrust",
    "jailBuildPermissions",
    "lowDownloadThreshold",
    "minimumPackageAge",
    "strictDepBuilds",
];

/// The workspace yaml's registries, which every heir takes as it does an `.npmrc`'s.
const REGISTRIES: [&str; 3] = ["namedRegistries", "registries", "registry"];

/// The workspace yaml's older spellings of `allowBuilds`, no settings of their own.
const BUILD_LISTS: [&str; 3] = [
    "ignoredBuiltDependencies",
    "neverBuiltDependencies",
    "onlyBuiltDependencies",
];

impl Heir {
    fn settings(self) -> impl Iterator<Item = &'static SettingMeta> {
        let builds = match self {
            Self::Scratch => &[][..],
            Self::Enclosed => &BUILDS_AND_ADDITIONS[..],
        };
        INHERITED.iter().chain(builds).copied().filter_map(find)
    }

    /// Whether this install takes the setting an `.npmrc` key spells.
    pub fn takes_npmrc_key(self, key: &str) -> bool {
        self.settings().any(|it| it.npmrc_keys.contains(&key))
    }

    /// Whether this install takes a top-level key of the workspace yaml.
    pub fn takes_workspace_yaml_key(self, key: &str) -> bool {
        REGISTRIES.contains(&key)
            || self == Self::Enclosed && BUILD_LISTS.contains(&key)
            || self
                .settings()
                .any(|it| it.workspace_yaml_keys.contains(&key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_inherited_name_is_a_setting() {
        for name in INHERITED.iter().chain(&BUILDS_AND_ADDITIONS) {
            assert!(
                crate::meta::find_unfiltered(name).is_some(),
                "unknown setting {name}"
            );
        }
    }

    #[test]
    fn only_an_enclosed_project_takes_the_build_approvals() {
        for key in [
            "allowBuilds",
            "strictDepBuilds",
            "ignoredBuiltDependencies",
            "onlyBuiltDependencies",
        ] {
            assert!(Heir::Enclosed.takes_workspace_yaml_key(key), "{key}");
            assert!(!Heir::Scratch.takes_workspace_yaml_key(key), "{key}");
        }
        for heir in [Heir::Scratch, Heir::Enclosed] {
            assert!(heir.takes_workspace_yaml_key("minimumReleaseAge"));
            assert!(heir.takes_workspace_yaml_key("registries"));
            assert!(heir.takes_npmrc_key("ignore-scripts"));
            assert!(!heir.takes_workspace_yaml_key("nodeLinker"));
            assert!(!heir.takes_workspace_yaml_key("overrides"));
        }
    }
}
