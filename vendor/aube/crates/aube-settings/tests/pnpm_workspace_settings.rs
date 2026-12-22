//! Every setting pnpm reads from `pnpm-workspace.yaml` is read from it here too,
//! or is named below with the reason it isn't. The names are recorded from
//! pnpm's source by tests/reference-answers/record.mjs, so a setting a later
//! pnpm adds fails this test until somebody decides about it.

use aube_manifest::WorkspaceConfig;
use aube_settings::meta::all_unfiltered;
use std::collections::BTreeSet;

const NOT_READ: &[(&str, &[&str])] = &[
    (
        "the host picks the layout of `node_modules`",
        &[
            "enableModulesDir",
            "externalDependencies",
            "nodeExperimentalPackageMap",
            "nodePackageMap",
            "nodePackageMapType",
            "symlink",
            "virtualStoreDirMaxLength",
            "virtualStoreOnly",
            "virtualStoreType",
        ],
    ),
    (
        "a committed file may not redirect requests, weaken TLS or hold credentials; \
         the registry client warns",
        &[
            "_auth",
            "httpProxy",
            "httpsProxy",
            "noProxy",
            "noproxy",
            "npmrcAuthFile",
            "proxy",
            "strictSsl",
        ],
    ),
    (
        "nothing under Nub reads it, from any file",
        &[
            "color",
            "enablePrePostScripts",
            "loglevel",
            "optimisticRepeatInstall",
            "updateNotifier",
            "useBetaCli",
            "useStderr",
        ],
    ),
    (
        "a flag of the commands it applies to, and no setting yet",
        &[
            "access",
            "aggregateOutput",
            "bail",
            "failIfNoMatch",
            "frozenLockfile",
            "gitChecks",
            "gitTagVersion",
            "ignoreWorkspace",
            "ignoreWorkspaceRootCheck",
            "initPackageManager",
            "initType",
            "offline",
            "optional",
            "patchesDir",
            "pending",
            "preferOffline",
            "provenance",
            "reporter",
            "reporterHidePrefix",
            "reverse",
            "saveCatalogName",
            "savePeer",
            "sort",
            "stream",
            "workspaceConcurrency",
        ],
    ),
    (
        "no such feature",
        &[
            "addMissingPeerTypes",
            "autoDedupe",
            "autoInstallPeersFromHighestMatch",
            "bootConfig",
            "cargo",
            "changedFilesIgnorePattern",
            "concurrencyGroups",
            "configDependencies",
            "dedupeInjectedDeps",
            "disallowWorkspaceCycles",
            "editor",
            "embedReadme",
            "forceIgnoresPlatform",
            "forceLegacyDeploy",
            "frozenStore",
            "ghReleaseTools",
            "ignoreWorkspaceCycles",
            "initAuthorEmail",
            "initAuthorName",
            "initAuthorUrl",
            "initLicense",
            "initVersion",
            "injectWorkspacePackages",
            "legacyDirFiltering",
            "maxTarballUnpackedSize",
            "mergeGitBranchLockfiles",
            "minimumReleaseAgeExcludePrune",
            "minimumReleaseAgeIgnoreMissingTime",
            "packageConfigs",
            "packageLock",
            "permissions",
            "pipelineBase",
            "pipelines",
            "pmOnFail",
            "pnprServer",
            "preferWorkspacePackages",
            "progress",
            "projectScopedOptionalPeers",
            "publishBranch",
            "publishWaitTimeout",
            "python",
            "referenceTime",
            "remoteCache",
            "remoteSideEffectsCache",
            "runtime",
            "skills",
            "skipManifestObfuscation",
            "storeIndexFormat",
            "syncInjectedDepsAfterScripts",
            "tagVersionPrefix",
            "tasks",
            "testPattern",
            "trustLockfile",
            "trustPolicyExcludePrune",
            "userAgent",
            "versioning",
            "warnUnusedOverrides",
        ],
    ),
];

/// Whether the settings table or a field of [`WorkspaceConfig`] takes `name`.
fn is_read(name: &str) -> bool {
    let in_table = all_unfiltered()
        .iter()
        .flat_map(|setting| setting.workspace_yaml_keys)
        .any(|key| key.split('.').next() == Some(name));
    // The fields differ in type, so one of these shapes parses for each.
    let is_field = || {
        ["null", "true", "x", "0", "{}", "[]"].iter().any(|value| {
            yaml_serde::from_str::<WorkspaceConfig>(&format!("{name}: {value}"))
                .is_ok_and(|config| !config.extra.contains_key(name))
        })
    };
    in_table || is_field()
}

#[test]
fn every_setting_pnpm_reads_from_the_workspace_file_is_read_or_accounted_for() {
    let answers: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../tests/reference-answers/settings.json"
    ))
    .unwrap();
    let recorded = answers["settings"].as_array().unwrap();
    let unread: BTreeSet<&str> = recorded
        .iter()
        .map(|name| name.as_str().unwrap())
        .filter(|name| !is_read(name))
        .collect();
    let named: BTreeSet<&str> = NOT_READ
        .iter()
        .flat_map(|(_, names)| *names)
        .copied()
        .collect();
    let missing: Vec<_> = unread.difference(&named).collect();
    let stale: Vec<_> = named.difference(&unread).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "{} reads these from pnpm-workspace.yaml and nothing here does: {missing:?}. Give each \
         `sources.workspaceYaml` in settings.toml, or a reason in NOT_READ.\nNo longer unread, \
         so NOT_READ should drop them: {stale:?}",
        answers["recorded"]
    );
}
