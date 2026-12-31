//! `nub pm use nub` — the full switch into nub identity — and the yaml
//! regeneration half of `nub pm use pnpm` (the exact reverse).
//!
//! Spec: `identity-policy` (no such document) (`pm use`, the four axioms) +
//! `workspace-yaml-migration` (no such document) (the exhaustive key table and
//! its Bun-names addendum). The two-mode model in one paragraph: compat mode
//! (default) plays the incumbent PM's role completely — its lockfile, its
//! config surface, its grammar. `pm use nub` is the explicit graduation:
//! `devEngines.packageManager {name:"nub", version:"^<ver>", onFail:"ignore"}`
//! (the non-locking cross-tool signal, always written) plus — ONLY on the
//! explicit `pm use nub@<exact>` opt-in — the hard `packageManager: "nub@<exact>"`
//! pin; the lockfile renamed (or converted) to `nub.lock` (pnpm-v9 bytes,
//! generic name), and `pnpm-workspace.yaml` ALWAYS migrated and deleted:
//!
//! - resolution-bearing keys → `package.json` under ecosystem-standard
//!   top-level names (`workspaces` incl. the object form,
//!   `workspaces.catalog(s)`, `overrides`, `patchedDependencies`, the
//!   three-state `allowScripts` map);
//! - settings → `.npmrc` (the same vocabulary, kebab spellings — one engine
//!   reads both homes, so this is a mechanical move, not a translation);
//! - engine-unsupported keys → warn-drop naming each (the three repo-wide
//!   inject *settings* warn-drop; plain `dependenciesMeta.injected` deps are
//!   supported and migrate);
//! - everything else (transient flags persisted in yaml, keys with no
//!   surviving home) → the loud warn tail. Nothing is ever dropped silently.
//!
//! The `package.json#pnpm.*` namespace is migrated through the same table and
//! removed — under nub identity that namespace is unread (config surface
//! follows role). `use pnpm` reverses the moves: lockfile renamed back,
//! `pnpm-workspace.yaml` regenerated from the package.json homes, the
//! migrated top-level keys removed, `packageManager: "pnpm@<resolved>"`
//! restored (see [`regenerate_workspace_yaml`]), and every setting put where
//! the pinned pnpm reads it ([`super::pnpm_settings`]).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::builds_move::{BuildsField, BuildsMove};
use super::present;
use super::use_align::{Alignment, FilesBefore, NUB_LOCKFILE};

/// Yaml/settings keys whose post-migration home is `.npmrc`, per the audit
/// table. Spellings are the camelCase yaml forms; emission converts to the
/// kebab alias via [`to_kebab_case`] (aube's settings codegen registers both
/// at build time, so the kebab line always parses). Objects and lists are
/// emitted as JSON values — the engine's npmrc readers parse both
/// (`object_setting_from_npmrc`, `parse_string_list`).
///
/// This is the HOME table, not the consumed set: an entry nub's embedder profile
/// declares unsupported is warn-dropped by the earlier profile arm and never
/// reaches this one. Entries deliberately stay listed so a setting that later
/// becomes consumed resumes migrating without a second edit here.
pub(super) const NPMRC_KEYS: &[&str] = &[
    // data-shaped keys whose only engine-readable post-yaml home is .npmrc
    // (Bun-names addendum: no manifest-commons squatting)
    "packageExtensions",
    "allowedDeprecatedVersions",
    "peerDependencyRules",
    "supportedArchitectures",
    "ignoredOptionalDependencies",
    // settings, alphabetical-ish, straight from the table
    "autoInstallPeers",
    "blockExoticSubdeps",
    "ca",
    "cacheDir",
    "cafile",
    "catalogMode",
    "cert",
    "childConcurrency",
    "ci",
    "cleanupUnusedCatalogs",
    "color",
    "dangerouslyAllowAllBuilds",
    "dedupeDirectDeps",
    "dedupePeerDependents",
    "dedupePeers",
    "deployAllFiles",
    "dlxCacheMaxAge",
    "enableGlobalVirtualStore",
    "enableModulesDir",
    "enablePrePostScripts",
    "engineStrict",
    "excludeLinksFromLockfile",
    "extendNodePath",
    "fetchMinSpeedKiBps",
    "fetchTimeout",
    "fetchWarnTimeoutMs",
    "gitBranchLockfile",
    "gitShallowHosts",
    "globalBinDir",
    "globalDir",
    "hoist",
    "hoistPattern",
    "hoistingLimits",
    "hoistWorkspacePackages",
    "httpProxy",
    "httpsProxy",
    "ignoreCompatibilityDb",
    "ignoreScripts",
    "key",
    "linkWorkspacePackages",
    "localAddress",
    "lockfile",
    "lockfileDir",
    "lockfileIncludeTarballUrl",
    "loglevel",
    "maxsockets",
    "mergeGitBranchLockfiles",
    "mergeGitBranchLockfilesBranchPattern",
    "minimumReleaseAge",
    "minimumReleaseAgeExclude",
    "minimumReleaseAgeStrict",
    "modulesCacheMaxAge",
    "modulesDir",
    "networkConcurrency",
    "nodeLinker",
    "nodeOptions",
    "nodeVersion",
    "noProxy",
    "noproxy",
    "npmPath",
    "npmrcAuthFile",
    "nodeDownloadMirrors",
    "optimisticRepeatInstall",
    "packageImportMethod",
    "peersSuffixMaxLength",
    "preferFrozenLockfile",
    "preferSymlinkedExecutables",
    "publicHoistPattern",
    "recursiveInstall",
    "registry",
    "registrySupportsTimeField",
    "requiredScripts",
    "resolutionMode",
    "resolvePeersFromWorkspaceRoot",
    "saveCatalogName",
    "savePrefix",
    "saveTypes",
    "saveWorkspaceProtocol",
    "scriptShell",
    "shamefullyHoist",
    "sharedWorkspaceLockfile",
    "shellEmulator",
    "sideEffectsCache",
    "sideEffectsCacheReadonly",
    "stateDir",
    "storeDir",
    "strictDepBuilds",
    "strictPeerDependencies",
    "strictSsl",
    "strictStorePkgContentCheck",
    "symlink",
    "tag",
    "trustPolicy",
    "trustPolicyExclude",
    "trustPolicyIgnoreAfter",
    "unsafePerm",
    "updateNotifier",
    "useBetaCli",
    "useStderr",
    "verifyDepsBeforeRun",
    "verifyStoreIntegrity",
    "virtualStoreDir",
    "virtualStoreDirMaxLength",
    "virtualStoreOnly",
    // npm-standard transient/publish keys: migrating to .npmrc is safe for
    // sibling tools even where the engine ignores them (table note).
    "umask",
    "depth",
    "otp",
    "scope",
    "access",
    "provenance",
];

/// Whether no pnpm release has the setting, as `notInPnpm` in the settings table marks it.
/// Nub reads it from `.npmrc` under every package manager.
pub(super) fn not_in_pnpm(name: &str) -> bool {
    let table = aube_settings::meta::all_unfiltered();
    table.iter().any(|it| it.name == name && it.not_in_pnpm)
}

/// Only a pnpm project can name registries.
const NAMED_REGISTRIES: &str = "named registry aliases are not implemented — inline the URLs as registry= / @scope:registry= in .npmrc";

/// Keys the engine has zero implementation for: warn-drop, naming each and
/// carrying the remedy/context note in the summary. (Plain
/// `dependenciesMeta.injected` deps ARE supported — the engine materializes
/// the hard-copy peer closure on install — so they do not block migration.
/// The three repo-wide *settings* below — `injectWorkspacePackages`,
/// `dedupeInjectedDeps`, `syncInjectedDepsAfterScripts` — are the only
/// not-yet-implemented inject features, and they warn-drop here.)
pub(super) const ENGINE_UNSUPPORTED: &[(&str, &str)] = &[
    (
        "configDependencies",
        "config-only install dependencies are not implemented",
    ),
    (
        "packageConfigs",
        "per-project setting override sets (pnpm v11) are not implemented",
    ),
    ("namedRegistries", NAMED_REGISTRIES),
    (
        "injectWorkspacePackages",
        "repo-wide auto-injection of every workspace dependency is not implemented — per-dependency dependenciesMeta.injected is honored",
    ),
    (
        "dedupeInjectedDeps",
        "deduplication of identical injected copies is not implemented — injected deps still install correctly, just not collapsed",
    ),
    (
        "syncInjectedDepsAfterScripts",
        "re-snapshotting injected deps after build scripts is not implemented — injected deps are materialized once at install",
    ),
    (
        "useNodeVersion",
        "nub owns Node provisioning — pin Node via devEngines.runtime / .node-version instead",
    ),
    (
        "executionEnv",
        "nub owns Node provisioning — pin Node via devEngines.runtime / .node-version instead",
    ),
    (
        "runtime",
        "nub owns Node provisioning — pin Node via devEngines.runtime / .node-version instead",
    ),
    (
        "runtimeOnFail",
        "nub owns Node provisioning — see `runtime`",
    ),
    (
        "allowUnusedPatches",
        "unreferenced patch files always error in the engine",
    ),
    (
        "ignorePatchFailures",
        "a patch that doesn't fit its package always stops the install",
    ),
    // Was migrated to a top-level `auditConfig` until nub stopped reading that
    // key. Reporting it is the whole point: the alternative is a conversion
    // that says it succeeded while the project's triaged advisories quietly
    // come back on the next audit.
    (
        "auditConfig",
        "nub has no persistent audit-ignore config — pass `nub audit --ignore <id>`, which takes advisory numbers, GHSA ids and CVE ids",
    ),
    (
        "fetchingConcurrency",
        "use network-concurrency in .npmrc instead",
    ),
];

/// Keys with no destination: transient CLI flags persisted in yaml, features
/// without a surviving home, and the keys still awaiting a design decision
/// (`includeWorkspaceRoot`, `pnpmfile`, `workspaceConcurrency`, `saveExact`,
/// `jailBuildPermissions`, `pnpmfilePath` — conservative warn-tail until
/// ruled). Listed loudly in the summary, never silently dropped.
pub(super) const WARN_TAIL: &[&str] = &[
    "agent",
    "aggregateOutput",
    "allowSameVersion",
    "auditLevel",
    "bail",
    "changedFilesIgnorePattern",
    "commitHooks",
    "configDir",
    "dev",
    "dir",
    "disallowWorkspaceCycles",
    "embedReadme",
    "failIfNoMatch",
    "filter",
    "filterProd",
    "frozenLockfile",
    "gitChecks",
    "gitTagVersion",
    "globalPath",
    "globalPnpmfile",
    "globalVirtualStoreDir",
    "ignorePnpmfile",
    "ignoreWorkspace",
    "ignoreWorkspaceCycles",
    "ignoreWorkspaceRootCheck",
    "includeWorkspaceRoot",
    "initPackageManager",
    "initType",
    "jailBuildPermissions",
    "legacyDirFiltering",
    "lockfileOnly",
    "message",
    "minimumReleaseAgeIgnoreMissingTime",
    "offline",
    "packDestination",
    "packGzipLevel",
    "patchesDir",
    "pmOnFail",
    "pnpmfile",
    "pnpmfilePath",
    "preferOffline",
    "preferWorkspacePackages",
    "preserveAbsolutePaths",
    "production",
    "publishBranch",
    "reporter",
    "reporterHidePrefix",
    "save",
    "saveDev",
    "saveExact",
    "saveOptional",
    "savePeer",
    "saveProd",
    "scriptsPrependNodePath",
    "signGitTag",
    "sort",
    "stream",
    "tagVersionPrefix",
    "testPattern",
    "trustLockfile",
    "userAgent",
    "workspaceConcurrency",
    "workspacePackages",
    "workspaceRoot",
    "yes",
];

/// Camel → kebab, byte-for-byte the algorithm in aube-settings' codegen
/// (`vendor/aube/crates/aube-settings/build.rs::to_kebab_case`), so every
/// emitted `.npmrc` key is exactly the kebab alias the engine registered.
pub(super) fn to_kebab_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_lower = false;
    for c in s.chars() {
        if c == '.' {
            out.push(c);
            prev_lower = false;
        } else if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(c);
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out
}

/// A `.npmrc` value for a migrated setting: scalars verbatim, lists/objects
/// as JSON (both parse — `parse_string_list` accepts JSON-ish arrays,
/// `object_setting_from_npmrc` parses JSON objects).
pub(super) fn npmrc_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// The planned migration of one source (`pnpm-workspace.yaml` ∪
/// `package.json#pnpm.*`) into the nub-mode homes. Pure data — computed
/// before any write so refusals fire first and the summary can be exact.
#[derive(Debug, Default)]
pub(crate) struct YamlMigration {
    /// `workspaces` packages array (yaml `packages`).
    pub packages: Option<Value>,
    /// `workspaces.catalog` (default catalog).
    pub catalog: Option<Value>,
    /// `workspaces.catalogs` (named catalogs).
    pub catalogs: Option<Value>,
    /// Top-level `overrides` entries.
    pub overrides: Option<Map<String, Value>>,
    /// Top-level `patchedDependencies` entries (paths verbatim — the yaml
    /// and package.json live in the same directory, so relative patch paths
    /// stay correct).
    pub patched_dependencies: Option<Map<String, Value>>,
    /// Entries for the top-level three-state `allowScripts` map. Folds the
    /// legacy trio: `onlyBuiltDependencies` → `true`, `neverBuiltDependencies`
    /// / `ignoredBuiltDependencies` → `false` (asked-and-answered, not
    /// security denial). Explicit pnpm `allowBuilds` entries win the fold.
    pub allow_builds: Option<Map<String, Value>>,
    /// `.npmrc` lines to append, as `(key, value)` (key already kebab).
    pub npmrc: Vec<(String, String)>,
    /// Engine-unsupported keys found, as `key — note` summary lines.
    pub dropped: Vec<String>,
    /// Warn-tail keys found (no destination), with provenance.
    pub tail: Vec<String>,
    /// Extra advisories (pnp linker, non-default modulesDir, …).
    pub notes: Vec<String>,
}

/// Categorize every key of the merged source per the audit table. `source`
/// is the yaml mapping with `package.json#pnpm.*` entries merged UNDER it
/// (yaml wins on duplicate keys — under pnpm v11 the yaml was the live
/// value). Refusals (`onlyBuiltDependenciesFile`) bail here, before any
/// write anywhere.
pub(crate) fn plan_migration(source: &Map<String, Value>) -> Result<YamlMigration> {
    let mut m = YamlMigration::default();
    let mut supported_arch: Map<String, Value> = source
        .get("supportedArchitectures")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if source.contains_key("onlyBuiltDependenciesFile") {
        bail!(
            "pnpm-workspace.yaml sets `onlyBuiltDependenciesFile` — an external build \
             allowlist file the engine can't consume. Inline its package names into \
             `onlyBuiltDependencies` (or an `allowBuilds` map), then rerun `nub pm use nub`."
        );
    }

    let allow_builds = fold_build_lists(source);

    for (key, value) in source {
        // Looked up once, ahead of the match, because a match GUARD cannot bind
        // what it tests and the arm needs the same meta to reach the advice.
        let unsupported = aube_settings::meta::unsupported_for_key(key);
        match key.as_str() {
            // structural / resolution-bearing → package.json
            "packages" => m.packages = Some(value.clone()),
            "catalog" => m.catalog = Some(value.clone()),
            "catalogs" => m.catalogs = Some(value.clone()),
            "overrides" => m.overrides = value.as_object().cloned(),
            "patchedDependencies" => m.patched_dependencies = value.as_object().cloned(),
            // handled by the folds above
            "allowBuilds"
            | "onlyBuiltDependencies"
            | "neverBuiltDependencies"
            | "ignoredBuiltDependencies" => {}
            // per-axis architecture filters fold into supportedArchitectures
            "cpu" | "os" | "libc" => {
                supported_arch.insert(key.clone(), value.clone());
            }
            "supportedArchitectures" => {} // seeded above
            // registry map explodes into individual npmrc keys; ${VAR} refs
            // survive verbatim (both engines env-substitute at read time).
            "registries" => {
                let key = |scope: &str| match scope {
                    "default" | "@" => "registry".to_string(),
                    scope if scope.starts_with('@') => format!("{scope}:registry"),
                    scope => format!("@{scope}:registry"),
                };
                for (name, entry) in value.as_object().into_iter().flatten() {
                    // pnpm 11.23's `<url>: { scopes: [<scope>], prefix: <name> }`.
                    let Some(entry) = entry.as_object() else {
                        m.npmrc.push((key(name), npmrc_value(entry)));
                        continue;
                    };
                    let scopes = entry.get("scopes").and_then(Value::as_array);
                    for scope in scopes.into_iter().flatten().filter_map(Value::as_str) {
                        m.npmrc.push((key(scope), name.clone()));
                    }
                    if entry.contains_key("prefix") {
                        m.dropped
                            .push(format!("registries.prefix — {NAMED_REGISTRIES}"));
                    }
                }
            }
            // only one subkey exists in both engines; dotted npmrc spelling
            "updateConfig" => {
                if let Some(ignore) = value.get("ignoreDependencies") {
                    m.npmrc.push((
                        "update-config.ignore-dependencies".into(),
                        npmrc_value(ignore),
                    ));
                }
            }
            _ if ENGINE_UNSUPPORTED.iter().any(|(k, _)| k == key) => {
                let note = ENGINE_UNSUPPORTED
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, n)| *n)
                    .unwrap_or_default();
                m.dropped.push(format!("{key} — {note}"));
            }
            // A setting nub's embedder profile declares it does not consume.
            // Asked BEFORE [`NPMRC_KEYS`] and derived from the profile rather
            // than a second hand-kept list, so the two cannot drift: migrating
            // one of these would move a value out of a file pnpm read into a
            // file nothing reads, and report it as migrated. The profile's own
            // advice line is the note, so the drop names the replacement.
            _ if unsupported.is_some() => {
                let note = unsupported
                    .and_then(|meta| aube_settings::meta::unsupported_advice(meta.name))
                    .unwrap_or_default();
                m.dropped.push(format!("{key} — {note}"));
            }
            _ if NPMRC_KEYS.contains(&key.as_str()) || not_in_pnpm(key) => {
                if key == "nodeLinker" && value.as_str() == Some("pnp") {
                    m.notes.push(
                        "node-linker=pnp migrated, but the pnp linker is not implemented — \
                         installs will use the isolated layout"
                            .into(),
                    );
                }
                if key == "modulesDir" && value.as_str().is_some_and(|v| v != "node_modules") {
                    m.notes.push(
                        "modulesDir is accepted but only its default (node_modules) is honored"
                            .into(),
                    );
                }
                m.npmrc.push((to_kebab_case(key), npmrc_value(value)));
            }
            _ if WARN_TAIL.contains(&key.as_str()) => m.tail.push(key.clone()),
            // pnpm assigns ANY camelCase key onto its config blindly; nub
            // can't map what it can't name — list it loudly.
            other => m.tail.push(format!("{other} (unrecognized key)")),
        }
    }

    if !allow_builds.is_empty() {
        m.allow_builds = Some(allow_builds);
    }
    // The folded supportedArchitectures map (cpu/os/libc absorbed) is the
    // single emission point — the literal match arms above keep the plain
    // NPMRC_KEYS path from double-emitting it.
    if !supported_arch.is_empty() {
        m.npmrc.push((
            "supported-architectures".into(),
            npmrc_value(&Value::Object(supported_arch)),
        ));
    }
    m.npmrc.sort();
    m.npmrc.dedup();
    m.tail.sort();
    m.dropped.sort();
    Ok(m)
}

/// The build settings of pnpm's `source` as one three-state `allowBuilds` map:
/// `onlyBuiltDependencies` → `true`, `neverBuiltDependencies` and
/// `ignoredBuiltDependencies` → `false` (asked and answered, not a security denial).
/// Explicit `allowBuilds` entries win.
pub(super) fn fold_build_lists(source: &Map<String, Value>) -> Map<String, Value> {
    let mut allow_builds = Map::new();
    for (key, value) in [
        ("onlyBuiltDependencies", true),
        ("neverBuiltDependencies", false),
        ("ignoredBuiltDependencies", false),
    ] {
        if let Some(names) = source.get(key).and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                allow_builds.insert(name.to_string(), Value::Bool(value));
            }
        }
    }
    if let Some(map) = source.get("allowBuilds").and_then(Value::as_object) {
        for (k, v) in map {
            allow_builds.insert(k.clone(), v.clone());
        }
    }
    allow_builds
}

/// Write nub's two identity fields onto the root manifest object: the exact
/// corepack-visible pin `packageManager: "nub@<v>"` — a HARD lock, written only
/// when `exact_pin` is `Some` (the `nub pm use nub@<exact>` opt-in or `nub pm
/// pin`), and REMOVED when `None` (the non-locking `nub pm use nub`, so the
/// field never contradicts the devEngines entry) — and, always, the
/// `devEngines.packageManager {name:"nub", version:"^<range>", onFail:"ignore"}`
/// signal beside it (sibling devEngines entries survive). The pair is kept in
/// lockstep by this one writer so the exact pin and the caret range can't drift.
///
/// `onFail:"ignore"` and not `"warn"`: the entry exists to be READ (it is the PM
/// signal nub's unbranded lockfile withholds), and detectors read `name`/`version`
/// only. `"warn"` additionally asks npm to ENFORCE it, which npm does on every
/// command in the project — including `npx`, which manages no dependencies at all
/// — for a mismatch npm can never satisfy, since "nub" is not npm. That is a
/// permanent unactionable warning block bought for no detection benefit. Note the
/// asymmetry with [`nub_core::pm::resolve::write_declared_pm`], which keeps
/// `"warn"` when declaring a FOREIGN manager: there the warning names a manager
/// the user can actually switch to.
/// Shared by the full into-nub switch ([`apply_manifest_edits`]) and the
/// lightweight lock (`nub pm pin`), which writes ONLY these two fields.
///
/// Why the pin stays EXACT while only devEngines carries a `^` range: turbo
/// enforces exact 3-part semver on BOTH fields, so a range anywhere the signal
/// lives costs turbo recognition. The range exists for nub's own self-shim to
/// satisfy, not for external detection.
// @lat: [[research/nub-field-write-vs-detection#Which field maximizes coverage]]
pub(crate) fn write_nub_identity_fields(
    obj: &mut Map<String, Value>,
    exact_pin: Option<&str>,
    range_version: &str,
) {
    match exact_pin {
        Some(v) => {
            obj.insert("packageManager".into(), Value::String(format!("nub@{v}")));
        }
        None => {
            obj.shift_remove("packageManager");
        }
    }
    let dev = obj
        .entry("devEngines")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(dev) = dev.as_object_mut() {
        dev.insert(
            "packageManager".into(),
            json!({ "name": "nub", "version": format!("^{range_version}"), "onFail": "ignore" }),
        );
    }
}

/// Apply the migration's package.json half onto the (already parsed) root
/// manifest object, plus the identity fields. Merge rules preserve the
/// pre-switch EFFECTIVE config:
///
/// - `workspaces` membership + catalogs: the yaml was authoritative under
///   pnpm (it shadows `package.json#workspaces`), so yaml values overwrite —
///   any differing pre-existing value is named in the returned notes.
/// - `overrides` / `patchedDependencies` / `allowScripts`:
///   per-key insert; an existing top-level entry wins (the engine's merge
///   already ranked top-level above the yaml), conflicts named. pnpm's
///   `allowBuilds` map lands under the neutral `allowScripts` name.
/// - `pnpm` namespace: removed (migrated through the same table by the
///   caller; unread under nub identity).
///
/// `workspaces` lands as a plain array when only membership exists, and as
/// the object form (`{packages?, catalog?, catalogs?}`) when catalogs are
/// present — packages-less object for single-package catalog repos. An
/// existing object form is updated in place, so keys the yaml does not supply
/// (a `catalog` it lacks, yarn's `nohoist`) are kept.
pub(crate) fn apply_manifest_edits(
    obj: &mut Map<String, Value>,
    m: &YamlMigration,
    exact_pin: Option<&str>,
    range_version: &str,
) -> Vec<String> {
    let mut notes = Vec::new();

    write_nub_identity_fields(obj, exact_pin, range_version);

    set_workspaces(obj, m, &mut notes);

    for (key, entries) in [
        ("overrides", &m.overrides),
        ("patchedDependencies", &m.patched_dependencies),
        (aube_manifest::ROOT_ALLOW_SCRIPTS_KEY, &m.allow_builds),
    ] {
        let Some(entries) = entries else { continue };
        let target = obj.entry(key).or_insert_with(|| Value::Object(Map::new()));
        let Some(target) = target.as_object_mut() else {
            notes.push(format!(
                "{key}: existing non-object package.json value left untouched; yaml \
                 entries NOT migrated — resolve by hand"
            ));
            continue;
        };
        for (k, v) in entries {
            match target.get(k) {
                Some(existing) if existing != v => notes.push(format!(
                    "{key}.{k}: package.json already sets {existing} — kept (top-level wins); \
                     yaml value {v} dropped"
                )),
                Some(_) => {}
                None => {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
    }
    obj.shift_remove("pnpm");
    notes
}

/// Write `m`'s projects and catalogs to `workspaces`: a plain array where only
/// the projects are listed, else the object form.
fn set_workspaces(obj: &mut Map<String, Value>, m: &YamlMigration, notes: &mut Vec<String>) {
    let has_catalogs = m.catalog.is_some() || m.catalogs.is_some();
    if m.packages.is_none() && !has_catalogs {
        return;
    }
    // What is there is the base, so the keys the yaml does not carry survive: a
    // bun-style `catalog` the yaml lacks, yarn's `nohoist`. Only the keys the yaml
    // supplies are replaced.
    let mut ws = take_workspaces(obj);
    if let Some(packages) = &m.packages {
        // The root alone is what a project without a list has.
        let (replaced, note) = match names_projects(packages) {
            true => (
                ws.insert("packages".into(), packages.clone()),
                "pnpm-workspace.yaml packages replaced a differing package.json#workspaces value",
            ),
            false => (
                ws.shift_remove("packages"),
                "removed the list in package.json, as pnpm-workspace.yaml names no projects",
            ),
        };
        if replaced.is_some_and(|prev| prev != *packages) {
            notes.push(format!(
                "workspaces: {note} (the yaml was authoritative under pnpm)"
            ));
        }
    }
    // The yaml's default catalog replaces the one that is there under either name.
    let named = (m.catalogs.as_ref()).is_some_and(|catalogs| catalogs.get("default").is_some());
    if named || m.catalog.is_some() {
        join_default_catalog(&mut ws, named);
    }
    for (key, new) in [("catalog", &m.catalog), ("catalogs", &m.catalogs)] {
        let Some(new) = new else { continue };
        if ws.get(key).is_some_and(|prev| prev != new) {
            notes.push(format!(
                "workspaces.{key}: pnpm-workspace.yaml value replaced a differing \
                 package.json#workspaces.{key} value (the yaml was authoritative under pnpm)"
            ));
        }
        ws.insert(key.into(), new.clone());
    }
    if ws.is_empty() {
        obj.shift_remove("workspaces");
        return;
    }
    // Membership alone keeps the plain array form.
    let value = if ws.keys().all(|key| key == "packages") {
        ws.shift_remove("packages")
            .unwrap_or_else(|| Value::Array(vec![]))
    } else {
        Value::Object(ws)
    };
    obj.insert("workspaces".into(), value);
}

/// `key=value` for the summary, without a login in the value.
fn shown(key: &str, value: &str) -> String {
    let shown = match key.contains("proxy") {
        true => aube_util::url::proxy_without_login(value).into_owned(),
        false => aube_util::url::redact_url(value),
    };
    format!("{key}={shown}")
}

/// What [`append_npmrc`] did, by the lines and keys that the summary names.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct NpmrcEdits {
    added: Vec<String>,
    replaced: Vec<String>,
    /// The keys that the file already had.
    kept: Vec<String>,
}

impl NpmrcEdits {
    fn print(&self) {
        for line in &self.added {
            println!("  .npmrc: + {line}");
        }
        for line in &self.replaced {
            println!("  .npmrc: {line} (replaces a value that pnpm-workspace.yaml outranked)");
        }
    }
}

/// Add migrated settings to `<root>/.npmrc` (created if absent) after its
/// other settings, above any `[section]`. A key that the file already sets keeps its
/// value, which outranked the yaml's, but for the keys of `outranking`.
fn append_npmrc(
    root: &Path,
    lines: &[(String, String)],
    outranking: &[(String, String)],
) -> Result<NpmrcEdits> {
    let mut edits = NpmrcEdits::default();
    if lines.is_empty() {
        return Ok(edits);
    }
    let path = root.join(".npmrc");
    // Only a missing file reads as empty. Any other read failure (a UTF-16
    // `.npmrc` from a Windows shell redirect is the common one) must stop the
    // switch: treating it as empty would write the migrated lines over it.
    let existing = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let set = aube_npmrc::entries(&existing);
    let mut replacements = Vec::new();
    let mut body = String::new();
    for (key, value) in lines {
        let is_key = |(it, _): &&(String, String)| {
            to_kebab_case(aube_settings::npmrc_base_key(it)) == to_kebab_case(key)
        };
        if let Some((_, old)) = set.iter().rfind(is_key) {
            if old != value && outranking.iter().any(|it| is_key(&it)) {
                let spellings: Vec<_> = set.iter().filter(is_key).map(|it| it.0.clone()).collect();
                replacements.push((spellings, key, value));
                edits.replaced.push(shown(key, value));
            } else {
                edits.kept.push(key.clone());
            }
            continue;
        }
        body.push_str(&format!(
            "{}={}\n",
            aube_npmrc::encode(key),
            aube_npmrc::encode(value)
        ));
        edits.added.push(shown(key, value));
    }
    if !body.is_empty() {
        let mut lines: Vec<&str> = aube_npmrc::lines(&existing).collect();
        let at = aube_npmrc::setting_insert_index(&lines);
        let content = if at == lines.len() {
            let mut content = existing.clone();
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content + &body
        } else {
            lines.splice(at..at, body.lines());
            lines.join("\n") + "\n"
        };
        std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
        aube_registry::config::reread_npmrc();
    }
    for (spellings, key, value) in replacements {
        super::store_config_family::npmrc_set(&path, &spellings, key, value)?;
    }
    Ok(edits)
}

/// The settings of `<root>/pnpm-workspace.yaml` as a JSON object, when present.
/// An empty file reads as an empty mapping.
pub(crate) fn read_workspace_yaml(root: &Path) -> Result<Option<Map<String, Value>>> {
    let path = root.join("pnpm-workspace.yaml");
    if !path.is_file() {
        return Ok(None);
    }
    let settings = aube_manifest::workspace::read_workspace_yaml(&path).map_err(present::carry)?;
    let json = serde_json::to_value(settings)
        .map_err(|e| anyhow::anyhow!("converting {}: {e}", path.display()))?;
    Ok(Some(json.as_object().cloned().unwrap_or_default()))
}

/// `.yarnrc.yml`'s `catalog` and `catalogs`, to add to `into`. Only Yarn reads
/// them there, so leaving Yarn moves them. `catalog` and `catalogs.default` name
/// one catalog, and pnpm refuses a file with both: its entries go where `into`
/// has it.
fn yarnrc_catalogs(root: &Path, into: &Map<String, Value>) -> Map<String, Value> {
    let mut catalogs = aube_manifest::workspace::YarnCatalogs::load(root).by_name();
    let named = into.get("catalogs").and_then(|named| named.get("default"));
    let mut out = Map::new();
    if named.is_none()
        && let Some(default) = catalogs.remove("default")
    {
        out.insert("catalog".into(), json!(default));
    }
    if !catalogs.is_empty() {
        out.insert("catalogs".into(), json!(catalogs));
    }
    out
}

/// Add what `into` lacks from `from`, entry by entry.
pub(super) fn fill_in(into: &mut Map<String, Value>, from: &Map<String, Value>) {
    for (key, value) in from {
        match (into.get_mut(key), value) {
            (None, _) => {
                into.insert(key.clone(), value.clone());
            }
            (Some(Value::Object(into)), Value::Object(from)) => fill_in(into, from),
            (Some(_), _) => {}
        }
    }
}

/// Put the default catalog of `settings` under `catalogs.default` if `named`, and else
/// under `catalog`. The two are one catalog, and pnpm refuses a file with both. For a
/// package that is in both, `catalogs.default` counts, as it does for Nub.
fn join_default_catalog(settings: &mut Map<String, Value>, named: bool) {
    if settings.get("catalogs").is_some_and(|it| !it.is_object()) {
        return;
    }
    let mut catalogs = match settings.shift_remove("catalogs") {
        Some(Value::Object(catalogs)) => catalogs,
        _ => Map::new(),
    };
    let default = catalogs.shift_remove("default");
    let plain = settings.shift_remove("catalog");
    let joined = match (default, plain) {
        (Some(Value::Object(mut default)), Some(Value::Object(plain))) => {
            fill_in(&mut default, &plain);
            Some(Value::Object(default))
        }
        (default, plain) => default.or(plain),
    };
    if let Some(joined) = joined {
        let (home, name) = match named {
            true => (&mut catalogs, "default"),
            false => (&mut *settings, "catalog"),
        };
        home.insert(name.into(), joined);
    }
    if !catalogs.is_empty() {
        settings.insert("catalogs".into(), Value::Object(catalogs));
    }
}

/// Add `.yarnrc.yml`'s catalogs to `workspaces` in `package.json`, where both Nub
/// and Bun read them.
pub(crate) fn add_yarnrc_catalogs_to_manifest(root: &Path, to_bun: bool) -> Result<()> {
    if yarnrc_catalogs(root, &Map::new()).is_empty() {
        return Ok(());
    }
    nub_core::pm::resolve::edit_root_manifest(root, |manifest| {
        // Bun stops reading the top-level ones once `workspaces` has any.
        if to_bun {
            nest_bun_catalogs(manifest);
        }
        let mut workspaces = take_workspaces(manifest);
        let catalogs = yarnrc_catalogs(root, &workspaces);
        fill_in(&mut workspaces, &catalogs);
        manifest.insert("workspaces".into(), Value::Object(workspaces));
    })?;
    Ok(())
}

/// Take each folder without a `package.json` out of the list in `workspaces`. Bun stops over
/// one that the list names, and the other package managers skip it. An empty folder stays: it
/// can be a submodule that isn't checked out.
pub(crate) fn leave_out_missing_projects(root: &Path) -> Result<()> {
    let is_missing = |entry: &str| {
        let is_pattern = entry.starts_with('!') || entry.contains(['*', '?', '[', '{']);
        let folder = root.join(entry);
        let is_empty = || std::fs::read_dir(&folder).is_ok_and(|mut it| it.next().is_none());
        !is_pattern && !folder.join("package.json").is_file() && !is_empty()
    };
    let mut missing = Vec::new();
    nub_core::pm::resolve::edit_manifest_at(root, |manifest| {
        let list = match manifest.get_mut("workspaces") {
            Some(Value::Object(workspaces)) => workspaces.get_mut("packages"),
            list => list,
        };
        if let Some(Value::Array(list)) = list {
            let gone = list.extract_if(.., |it| it.as_str().is_some_and(is_missing));
            missing.extend(gone);
        }
    })?;
    for entry in missing {
        println!("  package.json: {entry} left out of workspaces (it has no package.json)");
    }
    Ok(())
}

/// Take the catalogs out of `.yarnrc.yml`, whose comments and other settings stay,
/// now that `home` has them. Only once the lockfile is converted: a switch that
/// failed until then starts over from a `yarn.lock` that needs them.
pub(crate) fn remove_yarnrc_catalogs(root: &Path, home: &str) -> Result<()> {
    if yarnrc_catalogs(root, &Map::new()).is_empty() {
        return Ok(());
    }
    let path = root.join(".yarnrc.yml");
    aube_manifest::workspace::edit_workspace_yaml(&path, |settings| {
        settings.shift_remove("catalog");
        settings.shift_remove("catalogs");
        Ok(())
    })
    .map_err(present::carry)
    .with_context(|| format!("editing {}", path.display()))?;
    println!("  .yarnrc.yml: catalogs moved to {home}");
    Ok(())
}

/// Whether a list of project patterns names another project than the workspace root,
/// which is one in any case.
fn names_projects(packages: &Value) -> bool {
    let is_root = |pattern: &Value| matches!(pattern.as_str(), Some("." | "./"));
    !packages
        .as_array()
        .is_some_and(|list| list.iter().all(is_root))
}

/// What `pnpm-workspace.yaml` says about the workspace itself. npm, Yarn and Bun
/// read that from `workspaces` in `package.json`, so a switch from pnpm moves it
/// there: the projects, and to Bun the catalogs, which npm and Yarn don't read
/// from that field. The registries go to `.npmrc`, or a scope's packages would come from
/// another one.
pub(crate) struct WorkspaceMove {
    found: YamlMigration,
    /// The keys of `found`.
    moved: Vec<String>,
    /// The other settings in the file, which only pnpm reads.
    left: Vec<String>,
    /// As `.npmrc` spells them.
    registries: Vec<(String, String)>,
}

impl WorkspaceMove {
    /// Only for a pnpm project: in any other the file is not read, and may be stale.
    pub(crate) fn plan(root: &Path, target: &str) -> Result<Option<Self>> {
        let Some(yaml) = read_workspace_yaml(root)? else {
            return Ok(None);
        };
        let (mut found, mut moved, mut left) = (YamlMigration::default(), vec![], vec![]);
        // Without a list the root is the only project, whatever `package.json` says.
        found.packages = Some(json!([]));
        for (key, value) in yaml {
            let slot = match (key.as_str(), &value) {
                ("packages", Value::Array(_)) if !names_projects(&value) => continue,
                ("packages", Value::Array(_)) => &mut found.packages,
                ("catalog", Value::Object(_)) if target == "bun" => &mut found.catalog,
                ("catalogs", Value::Object(_)) if target == "bun" => &mut found.catalogs,
                _ => {
                    left.push(key);
                    continue;
                }
            };
            *slot = Some(value);
            moved.push(key);
        }
        // The project's own come last.
        let registries: BTreeMap<_, _> = aube_registry::config::workspace_yaml_registries(root)
            .into_iter()
            .collect();
        Ok(Some(Self {
            found,
            moved,
            left,
            registries: registries.into_iter().collect(),
        }))
    }

    /// Add the registries to `.npmrc`, over what it has for them: pnpm goes by the yaml.
    pub(crate) fn write_npmrc(&self, root: &Path) -> Result<()> {
        append_npmrc(root, &self.registries, &self.registries)?.print();
        Ok(())
    }

    /// Add it to `package.json`, before the lockfile is converted: the writers ask
    /// the new package manager's files for the projects.
    pub(crate) fn write_manifest(&self, root: &Path) -> Result<()> {
        let mut notes = Vec::new();
        nub_core::pm::resolve::edit_root_manifest(root, |manifest| {
            set_workspaces(manifest, &self.found, &mut notes);
        })?;
        for note in notes {
            println!("  note: {note}");
        }
        Ok(())
    }

    /// Take it out of `pnpm-workspace.yaml`, once nothing can fail any more, and `others`,
    /// which moved to fields of the same names.
    pub(crate) fn clear_yaml(mut self, root: &Path, target: &str, others: &[&str]) -> Result<()> {
        let path = root.join("pnpm-workspace.yaml");
        if !others.is_empty() {
            self.left.retain(|key| !others.contains(&key.as_str()));
            println!(
                "  pnpm-workspace.yaml: {} moved to package.json",
                others.join(", ")
            );
        }
        if !self.moved.is_empty() {
            println!(
                "  pnpm-workspace.yaml: {} moved to package.json#workspaces",
                self.moved.join(", ")
            );
        }
        if self.left.is_empty() {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            println!("  pnpm-workspace.yaml: removed (nothing left in it)");
            return Ok(());
        }
        aube_manifest::workspace::edit_workspace_yaml(&path, |settings| {
            settings.retain(|key, _| {
                key.as_str()
                    .is_some_and(|key| self.left.iter().any(|it| it == key))
            });
            Ok(())
        })
        .map_err(present::carry)
        .with_context(|| format!("editing {}", path.display()))?;
        println!(
            "  pnpm-workspace.yaml: kept, though {target} doesn't read {}",
            self.left.join(", ")
        );
        Ok(())
    }
}

/// The files with the settings of a pnpm project.
pub(super) struct PnpmFiles {
    manifest: Value,
    yaml: Map<String, Value>,
    /// Whether its pnpm reads settings from `package.json`.
    reads_manifest: bool,
}

impl PnpmFiles {
    /// The engine's brand preflight must already have run.
    pub(super) fn read(root: &Path) -> Result<Self> {
        let path = root.join("package.json");
        Ok(Self {
            manifest: nub_core::package_json::load(&path)
                .with_context(|| format!("reading {}", path.display()))?,
            yaml: read_workspace_yaml(root)?.unwrap_or_default(),
            reads_manifest: aube_util::engine_context().pnpm_reads_manifest,
        })
    }

    /// What pnpm takes for `field`, and whether that is in `pnpm-workspace.yaml`.
    pub(super) fn get(&self, field: &str) -> Option<(&Value, bool)> {
        let own = self.manifest.get("pnpm").and_then(|pnpm| pnpm.get(field));
        // pnpm 10 leaves those in the workspace's file out then.
        let own = own.filter(|_| self.reads_manifest);
        Some((own.or_else(|| self.yaml.get(field))?, own.is_none()))
    }
}

/// The rules of a pnpm project for the packages it gets, which Bun reads in fields of
/// `package.json`. Bun's own migration from pnpm copies them there as well.
pub(crate) struct RulesForBun {
    /// The rules of each field, and whether `pnpm-workspace.yaml` has them.
    found: Vec<(&'static str, Map<String, Value>, bool)>,
    /// Whether the overrides include the `resolutions`, which Bun ignores beside `overrides`.
    has_resolutions: bool,
}

impl RulesForBun {
    /// As pnpm applies them.
    pub(crate) fn find(root: &Path) -> Result<Self> {
        let files = PnpmFiles::read(root)?;
        let of = |field: &'static str| {
            let (rules, in_yaml) = files.get(field)?;
            let rules = rules.as_object()?;
            (!rules.is_empty()).then(|| (field, rules.clone(), in_yaml))
        };
        let mut found: Vec<_> = (["overrides", "packageExtensions"].into_iter())
            .filter_map(of)
            .collect();
        let resolutions = files.manifest.get("resolutions");
        let resolutions = resolutions.and_then(Value::as_object);
        let resolutions = resolutions.filter(|_| super::reads_resolutions(root));
        let overrides = found.iter_mut().find(|it| it.0 == "overrides");
        let has_resolutions = match resolutions.zip(overrides) {
            Some((resolutions, (_, overrides, _))) => {
                fill_in(overrides, resolutions);
                true
            }
            None => false,
        };
        Ok(Self {
            found,
            has_resolutions,
        })
    }

    pub(crate) fn write(&self, root: &Path) -> Result<()> {
        if self.found.is_empty() {
            return Ok(());
        }
        nub_core::pm::resolve::edit_manifest_at(root, |manifest| {
            if self.has_resolutions {
                manifest.shift_remove("resolutions");
            }
            for (field, rules, in_yaml) in &self.found {
                if !in_yaml && let Some(Value::Object(pnpm)) = manifest.get_mut("pnpm") {
                    pnpm.shift_remove(*field);
                    if pnpm.is_empty() {
                        manifest.shift_remove("pnpm");
                    }
                }
                // pnpm didn't read what is there.
                let declared = manifest.entry(*field).or_insert_with(|| json!({}));
                match declared.as_object_mut() {
                    Some(declared) => declared.extend(rules.clone()),
                    None => *declared = Value::Object(rules.clone()),
                }
            }
        })?;
        for (field, _, in_yaml) in &self.found {
            let from = place_in_pnpm(field, *in_yaml);
            let and = match self.has_resolutions && *field == "overrides" {
                true => " and resolutions",
                false => "",
            };
            println!("  package.json: {field} written from {from}{and}");
        }
        Ok(())
    }

    /// The fields that `pnpm-workspace.yaml` still has.
    pub(crate) fn in_yaml(&self) -> impl Iterator<Item = &'static str> {
        let in_yaml = self.found.iter().filter(|it| it.2);
        in_yaml.map(|(field, _, _)| *field)
    }
}

/// The file with a setting of pnpm's, and its name where that is `package.json`.
pub(super) fn place_in_pnpm(field: &str, in_yaml: bool) -> String {
    match in_yaml {
        true => "pnpm-workspace.yaml".to_string(),
        false => format!("pnpm.{field}"),
    }
}

/// Which config home wins when `package.json#pnpm.*` and `pnpm-workspace.yaml`
/// set the SAME resolution key — a per-major fact of pnpm, not a fixed rule:
///
/// - **pnpm 9 / 10** (`PnpmNsWins`): `package.json#pnpm.*` is authoritative,
///   and a `pnpm.<key>` block REPLACES the yaml block WHOLESALE (empirically:
///   a v10 `pnpm.overrides` drops the yaml `overrides` entirely, even for
///   non-overlapping inner keys — the `recursive.ts:150` second-pass re-read).
/// - **pnpm 11** (`YamlWins`): the `pnpm.*` namespace is deprecated
///   (warn+ignore), so `pnpm-workspace.yaml` carries the live value.
///
/// `merged_source` merges at top-level-KEY granularity (a whole block wins or
/// loses; never a deep inner-key merge), so "replaces wholesale" is the
/// natural semantics on both sides — only the *winner* flips by major. Reading
/// the wrong rule mis-migrates a project that sets the same resolution key in
/// both homes (gap #6 in the pnpm migrate audit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VocabPrecedence {
    /// pnpm 9/10: `package.json#pnpm.*` wins, replacing the yaml block.
    PnpmNsWins,
    /// pnpm 11: `pnpm-workspace.yaml` wins.
    YamlWins,
}

/// The merged migration source: `pnpm-workspace.yaml` keys ∪
/// `package.json#pnpm.*` keys. On a DUPLICATE top-level key the winner is the
/// incumbent pnpm major's real rule (`precedence` — see [`VocabPrecedence`]),
/// and the winning block replaces the loser's wholesale; a key present in only
/// one home always migrates. Returns the source plus conflict notes for the
/// summary.
pub(crate) fn merged_source(
    yaml: Option<&Map<String, Value>>,
    pnpm_ns: Option<&Map<String, Value>>,
    precedence: VocabPrecedence,
) -> (Map<String, Value>, Vec<String>) {
    let mut merged = yaml.cloned().unwrap_or_default();
    let mut notes = Vec::new();
    if let Some(ns) = pnpm_ns {
        for (k, v) in ns {
            match merged.get(k) {
                // Same key in both homes, differing values: the major decides.
                Some(existing) if existing != v => match precedence {
                    VocabPrecedence::YamlWins => notes.push(format!(
                        "package.json#pnpm.{k} differs from the pnpm-workspace.yaml value — \
                         the yaml value migrated (pnpm 11 deprecates the pnpm.* namespace; \
                         the yaml is authoritative)"
                    )),
                    VocabPrecedence::PnpmNsWins => {
                        merged.insert(k.clone(), v.clone());
                        notes.push(format!(
                            "package.json#pnpm.{k} differs from the pnpm-workspace.yaml value — \
                             the package.json value migrated and the yaml block was dropped \
                             wholesale (pnpm 9/10: package.json#pnpm.* wins)"
                        ));
                    }
                },
                // Identical in both homes: nothing to choose, no note.
                Some(_) => {}
                // Present only in pnpm.*: always migrated.
                None => {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
    }
    (merged, notes)
}

/// Resolve the `pnpm.*` ↔ `pnpm-workspace.yaml` precedence for the incumbent
/// pnpm at `root`. Provably-v11+ → `YamlWins`; everything else (v9/v10, or an
/// undeclared / unparseable / non-pnpm pin) → `PnpmNsWins`, the dominant
/// v9/v10 model. An undeclared major can't be recovered from the lockfile (the
/// pnpm lock is `lockfileVersion: '9.0'` across all three majors), so the
/// declared `packageManager`/`devEngines` pin is the only signal — mirrors
/// `mod.rs::pnpm_incumbent_major_is_v11_plus`, keyed on the workspace `root`
/// being migrated rather than cwd. Read before `apply_manifest_edits` flips
/// the pin to `nub@`, while the incumbent `pnpm@x` is still present.
fn pnpm_vocab_precedence(root: &Path) -> VocabPrecedence {
    let major = nub_core::pm::resolve::declared_pm_version(root, "pnpm")
        .and_then(|v| super::parse_major_minor(&v).0);
    if major.is_some_and(|m| m >= 11) {
        VocabPrecedence::YamlWins
    } else {
        VocabPrecedence::PnpmNsWins
    }
}

/// `nub pm use nub` — the full switch. `root` is the workspace root (where
/// the declaration, lockfiles, yaml, and `.npmrc` live). `exact_pin` carries an
/// explicit `nub pm use nub@<version>` opt-in: `Some(v)` writes the hard
/// `packageManager: nub@<v>` pin (and bases the devEngines range on `v`); `None`
/// (bare `nub pm use nub`) writes only the non-locking devEngines caret range on
/// the running version. Prints the file-by-file summary; never silent.
pub(crate) fn run_use_nub(
    root: &Path,
    exact_pin: Option<&str>,
    before: &mut FilesBefore,
) -> Result<i32> {
    // The brand preflight registers the yaml names + nub.lock filename the
    // discovery below and the engine writers read.
    super::engine_brand_preflight();

    // ── plan everything before writing anything (refuse-early) ──────────
    let alignment = Alignment::plan(root, "nub", false, before)?;
    let from_bun = aube_util::engine_context().read_bun_config;
    // The migration below has those of a pnpm project.
    let from_pnpm = aube_util::engine_context().read_branded_pnpm_config;
    let builds = (!from_pnpm).then(|| BuildsMove::find(root, alignment.source()));
    let builds = builds.transpose()?;

    let manifest: Value = nub_core::package_json::load(root.join("package.json"))
        .with_context(|| format!("reading {}", root.join("package.json").display()))?;
    let pnpm_ns = manifest.get("pnpm").and_then(Value::as_object).cloned();

    // The incumbent pnpm major decides pnpm.* ↔ pnpm-workspace.yaml precedence
    // (gap #6): pnpm 9/10 = package.json#pnpm.* wins; pnpm 11 = yaml wins.
    // Resolved from the still-present `pnpm@x` pin before the manifest edits
    // below flip it to `nub@`.
    let precedence = pnpm_vocab_precedence(root);

    let yaml = read_workspace_yaml(root)?;
    let had_yaml = yaml.is_some();
    let (source, mut merge_notes) = merged_source(yaml.as_ref(), pnpm_ns.as_ref(), precedence);
    let mut migration = plan_migration(&source)?;
    migration.notes.append(&mut merge_notes);

    // Phantom-dependency warning gate (writeup §6): switching FROM a *hoisting*
    // PM (npm or yarn — flat node_modules) to nub's isolated default changes
    // the layout, so undeclared imports that only resolved via hoisting may
    // break. The switch no longer writes `node-linker=hoisted` to preserve the
    // flat layout (it once did; dropped 2026-06-28 to match the isolated+GVS
    // install default — the layout-preservation note is gone, the warning
    // stays). pnpm/bun are already isolated (non-hoisting), so they get no
    // warning; nor does a fresh project or a pnpm→nub rename. (Bun's lockfile
    // shape is flat-ish, but it is NOT a hoisting PM for phantom-deps purposes —
    // exclude it here.)
    let from_hoisting_pm = alignment.converts_from().is_some_and(|kind| {
        use aube_lockfile::LockfileKind::{Npm, NpmShrinkwrap, Yarn, YarnBerry};
        matches!(kind, Npm | NpmShrinkwrap | Yarn | YarnBerry)
    });
    // ── writes ──────────────────────────────────────────────────────────
    // The devEngines range is based on the pinned version when one is named
    // (`nub@<v>`), else the running binary. The exact `packageManager` field is
    // written only for the named-version opt-in (see `apply_manifest_edits`).
    let running_version = env!("CARGO_PKG_VERSION");
    let range_version = exact_pin.unwrap_or(running_version);
    // `.npmrc` first: the append skips keys already present, so a rerun after
    // any later failure repeats it harmlessly, while the manifest edit removes
    // the `pnpm` namespace this migration was planned from. Writing the
    // manifest first would let an `.npmrc` failure strand that namespace's
    // settings with no source left to migrate them from.
    // pnpm takes a registry from its yaml before any `.npmrc`, and from 10.6 every
    // setting. Nub took the layout from `.npmrc` alone.
    let mut outranking = aube_registry::config::workspace_yaml_entries(root);
    let yaml_outranks = super::pnpm_settings::yaml_outranks_npmrc(root);
    if yaml_outranks {
        let unlike_layout = |(key, _): &&(String, String)| !super::pnpm_settings::is_layout(key);
        outranking.extend(migration.npmrc.iter().filter(unlike_layout).cloned());
    }
    let npmrc = append_npmrc(root, &migration.npmrc, &outranking)?;
    let mut manifest_notes = Vec::new();
    let mut nested = false;
    nub_core::pm::resolve::edit_root_manifest(root, |obj| {
        nested = from_bun && nest_bun_catalogs(obj);
        manifest_notes = apply_manifest_edits(obj, &migration, exact_pin, range_version);
    })?;

    println!("using nub@{running_version}");
    if let Some(v) = exact_pin {
        println!("  package.json: packageManager = nub@{v}");
    }
    println!(
        "  package.json: devEngines.packageManager = {{ name: \"nub\", version: \"^{range_version}\", onFail: \"ignore\" }}"
    );
    if migration.packages.is_some() || migration.catalog.is_some() || migration.catalogs.is_some() {
        println!(
            "  package.json: workspaces (packages + catalogs) migrated from pnpm-workspace.yaml"
        );
    }
    if nested {
        println!("  package.json: top-level catalogs moved into workspaces");
    }
    for (key, present) in [
        ("overrides", migration.overrides.is_some()),
        (
            "patchedDependencies",
            migration.patched_dependencies.is_some(),
        ),
        (
            aube_manifest::ROOT_ALLOW_SCRIPTS_KEY,
            migration.allow_builds.is_some(),
        ),
    ] {
        if present {
            println!("  package.json: top-level {key} migrated");
        }
    }
    if pnpm_ns.is_some() {
        println!("  package.json: pnpm namespace removed (unread under nub identity)");
    }

    if let Some(builds) = builds {
        builds.write(root, BuildsField::AllowScripts)?;
    }
    alignment.write_patches(root, "nub")?;
    add_yarnrc_catalogs_to_manifest(root, false)?;

    // The lockfile gets the overrides of the project it is now.
    if alignment.records_config() {
        super::apply_engine_config_policy();
        super::scope_config_to_pin(root)?;
    }
    alignment.apply(root, "nub")?;

    // The yaml is ALWAYS deleted (the maintainer, 2026-06-10): every key has been
    // migrated, warn-dropped, or warn-tailed above — leaving the file would
    // recreate the dual-home shadowing `use nub` exists to end.
    if had_yaml {
        std::fs::remove_file(root.join("pnpm-workspace.yaml"))
            .context("removing pnpm-workspace.yaml")?;
        println!("  pnpm-workspace.yaml: deleted (all keys migrated or named below)");
    }
    remove_yarnrc_catalogs(root, "package.json#workspaces")?;

    npmrc.print();
    for key in &npmrc.kept {
        let why = match (super::pnpm_settings::is_layout(key), yaml_outranks) {
            (true, _) => "Nub took the layout from it",
            (false, true) => "the yaml has the same",
            (false, false) => "it already outranked the yaml",
        };
        println!("  .npmrc: {key} already set — existing value kept ({why})");
    }
    for note in migration.notes.iter().chain(manifest_notes.iter()) {
        println!("  note: {note}");
    }
    if !migration.dropped.is_empty() {
        println!("  dropped (engine-unsupported):");
        for line in &migration.dropped {
            println!("    - {line}");
        }
    }
    if !migration.tail.is_empty() {
        println!("  no destination (named, not migrated):");
        for key in &migration.tail {
            println!("    - {key}");
        }
    }

    // The consequences block: switching identity is a forcing function and
    // teammates on other tooling hit it immediately — say so here, not in a
    // support thread later.
    println!();
    println!("heads-up for teammates and tooling not on nub:");
    // The corepack hard-error is triggered by the exact `packageManager` field
    // only — corepack ignores `devEngines`, so the bare (range-only) switch does
    // not hit it.
    if exact_pin.is_some() {
        println!("  - corepack-enabled shells hard-error on packageManager \"nub@…\" —");
        println!("    fix: install nub (npm i -g @nubjs/nub) or `corepack disable`");
    }
    // By default, only 9 and 10 stop, and only at the exact field.
    if exact_pin.is_some() {
        println!("  - pnpm 9 and 10 refuse to run here (ERR_PNPM_OTHER_PM_EXPECTED) — by");
        println!("    design; other versions run and write a pnpm-lock.yaml of their own.");
    } else {
        println!("  - pnpm still runs here and writes a pnpm-lock.yaml of its own.");
    }
    println!("    `nub pm use pnpm` switches back");
    // Turborepo recognizes nub from 2.10.2 (vercel/turborepo#13120), through the
    // exact `packageManager` field only; 2.10.3 (vercel/turborepo#13189) also
    // accepts the devEngines range a bare switch writes.
    if exact_pin.is_some() {
        println!("  - turbo needs 2.10.2 or later to recognize nub");
    } else {
        println!("  - turbo needs 2.10.3 or later to recognize nub");
    }
    println!("  - hosted update bots (Renovate/Dependabot) can't regenerate {NUB_LOCKFILE} yet");
    println!("  - lockfile-sniffing deploy platforms won't auto-detect a PM — run installs");
    println!("    with nub in CI");

    // Phantom-dependency layout-change warning — only when switching FROM a
    // hoisting PM (npm/yarn). See `from_hoisting_pm` above.
    if from_hoisting_pm {
        warn_phantom_dependencies();
    }
    Ok(0)
}

/// The phantom-dependency warning emitted by `nub pm use nub` when the
/// incumbent was a *hoisting* PM (npm or yarn). nub's default layout is an
/// isolated, symlinked `node_modules` with no flat hoisting, so a package the
/// project imported but never declared in `package.json` (a phantom
/// dependency — visible only because npm/yarn's flat layout exposed it) may
/// stop resolving. One clear notice to stderr; dim-styled when stderr is a
/// terminal and `NO_COLOR` is unset (same gate as the rest of pm_engine).
fn warn_phantom_dependencies() {
    let dim = super::scope_warning_uses_dim();
    let lines = [
        "warning: nub uses an isolated node_modules (symlinked store, no hoisting);",
        "  npm and yarn use a flat, hoisted layout. Packages you imported but never",
        "  declared in package.json (\"phantom dependencies\") were only reachable via",
        "  that hoisting and may no longer resolve. If an install or run fails on a",
        "  missing module, add it to package.json explicitly — or add",
        "  node-linker=hoisted to .npmrc to keep the flat layout.",
    ];
    eprintln!();
    for line in lines {
        if dim {
            eprintln!("\x1b[2m{line}\x1b[0m");
        } else {
            eprintln!("{line}");
        }
    }
}

/// Fold the two manifest-root build-allowlist spellings into the single map
/// pnpm reads, with an explicit `false` beating any allow — the same deny-wins
/// rule the engine applies when one package is named by several sources.
///
/// Both arguments are passed because a manifest can legitimately carry both: the
/// rename refusal only guards paths that build an install session, and `nub pm
/// use pnpm` is not one. Order is irrelevant to the result; a denial in either
/// map survives.
///
/// `None` when neither name holds an object, which is what keeps a manifest with
/// nothing to migrate on the idempotent-rerun path.
fn merge_root_allow_maps(legacy: Option<&Value>, current: Option<&Value>) -> Option<Value> {
    let mut out: Option<Map<String, Value>> = None;
    for map in [legacy, current].into_iter().flatten() {
        let Some(map) = map.as_object() else { continue };
        let acc = out.get_or_insert_with(Map::new);
        for (key, value) in map {
            if acc.get(key) == Some(&Value::Bool(false)) {
                continue;
            }
            acc.insert(key.clone(), value.clone());
        }
    }
    out.map(Value::Object)
}

/// `workspaces` in its object form, leaving `null` in its place.
fn take_workspaces(manifest: &mut Map<String, Value>) -> Map<String, Value> {
    match manifest.get_mut("workspaces").map(Value::take) {
        Some(Value::Object(workspaces)) => workspaces,
        Some(packages @ Value::Array(_)) => Map::from_iter([("packages".into(), packages)]),
        // The bare string form is one pattern.
        Some(pattern @ Value::String(_)) => Map::from_iter([("packages".into(), json!([pattern]))]),
        _ => Map::new(),
    }
}

/// Move a bun workspace's top-level `catalog` and `catalogs` into `workspaces`,
/// the one of the two places that Nub reads outside a bun project.
pub(crate) fn nest_bun_catalogs(obj: &mut Map<String, Value>) -> bool {
    let manifest = serde_json::from_value(Value::Object(obj.clone()));
    let nested = manifest
        .is_ok_and(|manifest: aube_manifest::PackageJson| manifest.top_level_catalogs().is_some());
    if !nested {
        return false;
    }
    let mut workspaces = take_workspaces(obj);
    for key in ["catalog", "catalogs"] {
        if let Some(value) = obj.shift_remove(key) {
            workspaces.insert(key.into(), value);
        }
    }
    obj.insert("workspaces".into(), Value::Object(workspaces));
    true
}

/// The yaml-regeneration half of `nub pm use pnpm` — the exact reverse of
/// [`run_use_nub`]'s migration: collect the nub-mode homes out of
/// `package.json` (`workspaces` membership + catalogs, top-level `overrides`
/// / `patchedDependencies` / `allowScripts`, plus a legacy `auditConfig` left
/// by a pre-drop conversion), write them into
/// `pnpm-workspace.yaml` under pnpm's own key names (`allowScripts` →
/// `allowBuilds`; the rest keep their spelling), merging into an existing yaml
/// with package.json values
/// winning — they were the live config under nub), and remove the migrated
/// keys from `package.json`. A Yarn project's catalogs come from
/// `.yarnrc.yml`. Where the pinned pnpm reads the settings is
/// [`super::pnpm_settings`]'s to settle. Returns the summary lines; empty when
/// there was nothing to move (the idempotent rerun).
pub(crate) fn regenerate_workspace_yaml(root: &Path) -> Result<Vec<String>> {
    let manifest_path = root.join("package.json");
    let manifest: Value = nub_core::package_json::load(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;

    let mut yaml = read_workspace_yaml(root)?.unwrap_or_default();
    let (packages, catalog, catalogs) = match manifest.get("workspaces") {
        Some(packages @ Value::Array(_)) => (Some(packages.clone()), None, None),
        Some(Value::Object(workspaces)) => {
            let mut workspaces = workspaces.clone();
            let catalogs = yaml.get("catalogs");
            let named = catalogs.is_some_and(|it| it.get("default").is_some());
            join_default_catalog(&mut workspaces, named);
            let mut take = |key: &str| workspaces.shift_remove(key);
            (take("packages"), take("catalog"), take("catalogs"))
        }
        _ => (None, None, None),
    };
    let mut notes = Vec::new();
    let overrides = match manifest.get("overrides") {
        Some(Value::Object(declared)) => {
            let overrides = overrides_for_pnpm("overrides", declared, &mut notes);
            Some(Value::Object(overrides))
        }
        other => other.cloned(),
    };
    let patched = manifest.get("patchedDependencies").cloned();
    // The nub-mode home is the neutral top-level `allowScripts`; pnpm's home
    // for the same map is `allowBuilds`, so this one entry is renamed on the
    // way out rather than moved verbatim.
    //
    // The pre-cutover root key is read here too, and MERGED rather than chosen
    // between. This command never builds an install session, so the
    // `ERR_NUB_ALLOW_BUILDS_RENAMED` refusal cannot reach it — a project that
    // predates the rename, or that is part-way through it and carries both
    // spellings, would otherwise switch to pnpm with its build policy stranded
    // at a root key pnpm does not read. Taking one map wholesale would drop the
    // other's entries silently, and the entry that matters is a `false`: losing
    // a denial runs a script the project refused.
    let allow_builds = merge_root_allow_maps(
        manifest.get(aube_manifest::LEGACY_ROOT_ALLOW_BUILDS_KEY),
        manifest.get(aube_manifest::ROOT_ALLOW_SCRIPTS_KEY),
    );
    // Rescue only. `nub pm use nub` no longer writes this key — nub has no
    // persistent audit-ignore config — but a project converted before that
    // change still carries one, doing nothing. Carrying it back to pnpm's own
    // home is the one place it becomes live again, so the switch restores a
    // policy rather than leaving it stranded at a name nothing reads.
    let audit_config = manifest.get("auditConfig").cloned();

    if yarnrc_catalogs(root, &Map::new()).is_empty()
        && packages.is_none()
        && catalog.is_none()
        && catalogs.is_none()
        && overrides.is_none()
        && patched.is_none()
        && allow_builds.is_none()
        && audit_config.is_none()
    {
        return Ok(Vec::new());
    }

    let mut moved: Vec<&str> = Vec::new();
    for (key, value) in [
        ("packages", packages),
        ("catalog", catalog),
        ("catalogs", catalogs),
        ("overrides", overrides),
        ("patchedDependencies", patched),
        ("allowBuilds", allow_builds),
        ("auditConfig", audit_config),
    ] {
        if let Some(mut value) = value {
            // A denial or a catalog the manifest does not repeat has to outlast
            // the switch.
            if let ("allowBuilds" | "catalog" | "catalogs", Some(new), Some(Value::Object(held))) =
                (key, value.as_object_mut(), yaml.get(key))
            {
                fill_in(new, held);
            }
            yaml.insert(key.into(), value);
            moved.push(key);
        }
    }
    let from_manifest = !moved.is_empty();
    let yarn_catalogs = yarnrc_catalogs(root, &yaml);
    fill_in(&mut yaml, &yarn_catalogs);
    for key in ["catalog", "catalogs"] {
        if yarn_catalogs.contains_key(key) && !moved.contains(&key) {
            moved.push(key);
        }
    }

    let changed = moved
        .iter()
        .map(|key| {
            Ok((
                serde_yaml::Value::from(*key),
                aube_manifest::to_yaml_value(&yaml[*key])?,
            ))
        })
        .collect::<Result<serde_yaml::Mapping, serde_yaml::Error>>()
        .context("serializing pnpm-workspace.yaml")?;
    aube_manifest::workspace::edit_workspace_yaml(&root.join("pnpm-workspace.yaml"), |settings| {
        settings.extend(changed);
        Ok(())
    })
    .map_err(present::carry)?;

    nub_core::pm::resolve::edit_root_manifest(root, |obj| {
        // Only what moved leaves `workspaces`. A key the yaml did not take, such
        // as yarn's `nohoist`, stays where it was.
        let rest_is_empty = match obj.get_mut("workspaces") {
            Some(Value::Object(rest)) => {
                for key in ["packages", "catalog", "catalogs"] {
                    rest.shift_remove(key);
                }
                rest.is_empty()
            }
            _ => true,
        };
        if rest_is_empty {
            obj.shift_remove("workspaces");
        }
        for key in [
            "overrides",
            "patchedDependencies",
            aube_manifest::ROOT_ALLOW_SCRIPTS_KEY,
            // Cleared alongside the current spelling. Both were folded into the
            // one map written above, so removing only one would strand a
            // duplicate nothing reads.
            aube_manifest::LEGACY_ROOT_ALLOW_BUILDS_KEY,
            "auditConfig",
        ] {
            obj.shift_remove(key);
        }
    })?;

    let mut lines = vec![format!(
        "pnpm-workspace.yaml: written ({})",
        moved.join(", ")
    )];
    if from_manifest {
        lines.push("package.json: migrated keys moved back into pnpm-workspace.yaml".into());
    }
    lines.extend(notes);
    Ok(lines)
}

/// `text`, the key or the value of an override, without the `npm:` that `yarn set
/// resolution` puts before a range. pnpm 10 takes what follows for the name of a package,
/// and pnpm 12 refuses it in a key.
fn without_npm_protocol(text: &str) -> String {
    use aube_util::pkg::{NpmSpec, parse_npm_spec};
    let (mut plain, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("npm:") {
        plain.push_str(&rest[..at]);
        // `parent@npm:1.0.0/child@npm:^2.0.0`
        let spec = rest[at..].split('/').next().unwrap_or_default();
        if !matches!(parse_npm_spec(spec), Some(NpmSpec::Range(_))) {
            plain.push_str("npm:");
        }
        rest = &rest[at + "npm:".len()..];
    }
    plain + rest
}

/// `declared`, the project's `field`, as pnpm spells overrides. pnpm refuses the whole
/// file over npm's nested object, and stops on Yarn's `parent/child`. Its closest form is
/// a selector for a package's own dependencies, where `{"a": {"b": "1"}}` and `a/**/b`
/// also mean those further below, so `notes` says what changes.
pub(super) fn overrides_for_pnpm(
    field: &str,
    declared: &Map<String, Value>,
    notes: &mut Vec<String>,
) -> Map<String, Value> {
    let mut overrides = Map::new();
    let (mut narrower, mut dropped) = (Vec::new(), Vec::new());
    for (key, value) in aube_manifest::flatten_overrides(declared) {
        let selector = aube_util::overrides::pnpm_selector(&without_npm_protocol(&key));
        let Some((selector, means_less)) = selector else {
            dropped.push(format!("`{}: {value}`", key.replace(">**>", ">")));
            continue;
        };
        if means_less {
            narrower.push(format!("`{selector}`"));
        }
        overrides.insert(selector, without_npm_protocol(&value).into());
    }
    if !narrower.is_empty() {
        notes.push(format!(
            "{field}: pnpm applies {} to the package's own dependencies, not to those further \
             below",
            narrower.join(", ")
        ));
    }
    if !dropped.is_empty() {
        notes.push(format!(
            "{field}: removed {}, which pnpm has no form for",
            dropped.join(", ")
        ));
    }
    overrides
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(json: serde_json::Value) -> Map<String, Value> {
        json.as_object().cloned().unwrap()
    }

    #[test]
    fn an_override_for_pnpm_has_no_npm_before_a_range() {
        for (text, plain) in [
            ("npm:7.5.4", "7.5.4"),
            ("semver@npm:^7.5.3", "semver@^7.5.3"),
            (
                "@acme/tool@npm:1.0.0/semver@npm:^7.5.3",
                "@acme/tool@1.0.0/semver@^7.5.3",
            ),
            ("npm:other@^1.0.0", "npm:other@^1.0.0"),
            ("npm:@acme/other@1.0.0", "npm:@acme/other@1.0.0"),
            ("tool>semver", "tool>semver"),
        ] {
            assert_eq!(without_npm_protocol(text), plain);
        }
    }

    /// `pnpm.auditConfig` has no destination under nub identity, so the
    /// conversion must NAME it rather than write it somewhere nothing reads.
    ///
    /// It used to be migrated to a top-level `package.json` `auditConfig`.
    /// Once nub stopped reading that key the same write became a silent policy
    /// loss dressed as a successful migration — the project's triaged
    /// advisories would come back on the next audit with nothing said. The
    /// assertions are the two halves of "loud": it must not reach the manifest,
    /// and the summary must carry the remedy.
    #[test]
    fn an_audit_config_is_reported_as_unsupported_rather_than_migrated() {
        let m = plan_migration(&src(json!({
            "auditConfig": { "ignoreGhsas": ["GHSA-xxxx-yyyy-zzzz"] }
        })))
        .unwrap();

        let dropped = m.dropped.join("\n");
        assert!(
            dropped.contains("auditConfig"),
            "the conversion must name the key it could not carry: {dropped:?}"
        );
        assert!(
            dropped.contains("nub audit --ignore"),
            "and must name what replaces it: {dropped:?}"
        );
        assert!(
            !m.npmrc.iter().any(|(k, _)| k.contains("audit")),
            "no invented `.npmrc` home either: {:?}",
            m.npmrc
        );

        let mut manifest = Map::new();
        let notes = apply_manifest_edits(&mut manifest, &m, None, "^0.8.0");
        assert!(
            manifest.get("auditConfig").is_none(),
            "a key nub does not read must not be written to package.json: {manifest:?}"
        );
        assert!(
            !notes.join("\n").contains("auditConfig"),
            "and it must not be reported as moved: {notes:?}"
        );
    }

    #[test]
    fn migration_routes_each_table_family_to_its_home() {
        let m = plan_migration(&src(json!({
            // structural → package.json
            "packages": ["packages/*"],
            "catalog": { "react": "^18.0.0" },
            "overrides": { "lodash": "4.17.21" },
            "patchedDependencies": { "left-pad@1.3.0": "patches/left-pad.patch" },
            // build folds → three-state allowBuilds
            "onlyBuiltDependencies": ["esbuild"],
            "ignoredBuiltDependencies": ["fsevents"],
            "allowBuilds": { "sharp": true },
            // settings → .npmrc (kebab)
            "nodeLinker": "hoisted",
            "minimumReleaseAge": 1440,
            "hoistPattern": ["*"],
            "enableGlobalVirtualStore": false,
            // per-axis arch fold
            "supportedArchitectures": { "os": ["linux"] },
            "cpu": ["x64"],
            // engine-unsupported → warn-drop
            "configDependencies": { "x": "1.0.0" },
            // transient → warn tail
            "production": true,
            // unknown camelCase → warn tail, named
            "totallyMadeUpKey": 7
        })))
        .unwrap();

        assert_eq!(m.packages, Some(json!(["packages/*"])));
        assert_eq!(m.catalog, Some(json!({ "react": "^18.0.0" })));
        assert_eq!(
            m.overrides.as_ref().and_then(|o| o.get("lodash")),
            Some(&json!("4.17.21"))
        );
        assert!(m.patched_dependencies.is_some());

        let builds = m.allow_builds.as_ref().unwrap();
        assert_eq!(
            builds.get("esbuild"),
            Some(&json!(true)),
            "onlyBuilt → true"
        );
        assert_eq!(
            builds.get("fsevents"),
            Some(&json!(false)),
            "ignored → false"
        );
        assert_eq!(
            builds.get("sharp"),
            Some(&json!(true)),
            "explicit entry kept"
        );

        let npmrc: std::collections::BTreeMap<_, _> = m.npmrc.iter().cloned().collect();
        assert_eq!(
            npmrc.get("node-linker").map(String::as_str),
            Some("hoisted")
        );
        assert_eq!(
            npmrc.get("minimum-release-age").map(String::as_str),
            Some("1440")
        );
        assert_eq!(
            npmrc.get("hoist-pattern").map(String::as_str),
            Some(r#"["*"]"#)
        );
        assert_eq!(
            npmrc.get("enable-global-virtual-store").map(String::as_str),
            Some("false"),
            "the approved enableGlobalVirtualStore setting must still migrate to .npmrc"
        );
        // the arch fold lands cpu inside the supportedArchitectures JSON
        let arch = npmrc.get("supported-architectures").unwrap();
        assert!(arch.contains("linux") && arch.contains("x64"), "{arch}");

        assert!(
            m.dropped
                .iter()
                .any(|d| d.starts_with("configDependencies"))
        );
        assert!(m.tail.iter().any(|t| t == "production"));
        assert!(m.tail.iter().any(|t| t.contains("totallyMadeUpKey")));
    }

    #[test]
    fn gvs_setting_keeps_approved_npmrc_and_env_sources() {
        let settings = include_str!("../../../../vendor/aube/crates/aube-settings/settings.toml");
        let start = settings
            .find("[enableGlobalVirtualStore]")
            .expect("settings registry must define enableGlobalVirtualStore");
        let end = settings[start + 1..]
            .find("\n[")
            .map(|offset| start + 1 + offset)
            .unwrap_or(settings.len());
        let section = &settings[start..end];
        assert!(
            section.contains(r#"sources.npmrc = ["enableGlobalVirtualStore""#),
            "approved .npmrc camelCase source must remain configured:\n{section}"
        );
        assert!(
            section.contains("npm_config_enable_global_virtual_store"),
            "approved npm config env source must remain configured:\n{section}"
        );
    }

    #[test]
    fn registries_explode_and_only_built_file_refuses() {
        let m = plan_migration(&src(json!({
            "registries": {
                "default": "https://registry.example.com/",
                "@acme": "https://npm.acme.dev/",
                "https://own.example/": { "scopes": ["@own", "@other"], "prefix": "own" }
            }
        })))
        .unwrap();
        assert!(
            m.dropped[0].starts_with("registries.prefix"),
            "{:?}",
            m.dropped
        );
        let npmrc: std::collections::BTreeMap<_, _> = m.npmrc.iter().cloned().collect();
        assert_eq!(
            npmrc.get("registry").map(String::as_str),
            Some("https://registry.example.com/")
        );
        assert_eq!(
            npmrc.get("@acme:registry").map(String::as_str),
            Some("https://npm.acme.dev/")
        );
        for scope in ["@own:registry", "@other:registry"] {
            let url = npmrc.get(scope).map(String::as_str);
            assert_eq!(url, Some("https://own.example/"));
        }

        let err = plan_migration(&src(json!({ "onlyBuiltDependenciesFile": "builds.json" })))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("onlyBuiltDependenciesFile") && err.contains("nub pm use nub"),
            "refusal must name the key and the rerun remedy: {err}"
        );
    }

    #[test]
    fn manifest_edits_write_identity_workspaces_object_form_and_strip_pnpm_ns() {
        // Single-package catalog repo: packages-less workspaces object.
        let m = plan_migration(&src(json!({
            "catalog": { "react": "^18.0.0" }
        })))
        .unwrap();
        // Explicit `nub@<exact>` opt-in: the hard packageManager pin IS written.
        let mut obj = src(json!({ "name": "app", "pnpm": { "overrides": {} } }));
        apply_manifest_edits(&mut obj, &m, Some("0.1.0"), "0.1.0");

        assert_eq!(obj.get("packageManager"), Some(&json!("nub@0.1.0")));
        assert_eq!(
            obj.get("devEngines").unwrap().get("packageManager"),
            Some(&json!({ "name": "nub", "version": "^0.1.0", "onFail": "ignore" }))
        );
        assert_eq!(
            obj.get("workspaces"),
            Some(&json!({ "catalog": { "react": "^18.0.0" } })),
            "single-package catalogs land as a packages-less workspaces object"
        );
        assert!(obj.get("pnpm").is_none(), "pnpm namespace must be removed");

        // Bare `nub pm use nub` (None): devEngines range only, and any prior
        // packageManager (here the incumbent pnpm pin) is CLEARED so the field
        // never contradicts the nub devEngines entry.
        let mut obj = src(json!({ "name": "app", "packageManager": "pnpm@9.1.0" }));
        apply_manifest_edits(&mut obj, &m, None, "0.2.9");
        assert!(
            obj.get("packageManager").is_none(),
            "bare use nub writes no exact packageManager and clears the incumbent pin: {obj:?}"
        );
        assert_eq!(
            obj.get("devEngines").unwrap().get("packageManager"),
            Some(&json!({ "name": "nub", "version": "^0.2.9", "onFail": "ignore" })),
            "bare use nub still writes the non-locking devEngines range"
        );

        // Conflicting top-level override: package.json wins, named in notes.
        let m = plan_migration(&src(json!({
            "packages": ["packages/*"],
            "overrides": { "lodash": "4.17.21" }
        })))
        .unwrap();
        let mut obj = src(json!({ "name": "app", "overrides": { "lodash": "4.17.20" } }));
        let notes = apply_manifest_edits(&mut obj, &m, Some("0.1.0"), "0.1.0");
        assert_eq!(
            obj.get("overrides").unwrap().get("lodash"),
            Some(&json!("4.17.20")),
            "existing top-level override wins"
        );
        assert!(
            notes.iter().any(|n| n.contains("overrides.lodash")),
            "{notes:?}"
        );
        assert_eq!(
            obj.get("workspaces"),
            Some(&json!(["packages/*"])),
            "membership-only migration uses the plain array form"
        );
    }

    /// An object-form `package.json#workspaces` keeps every key the yaml does
    /// not supply. The yaml here carries membership only, so the manifest's
    /// own `catalog` and yarn's `nohoist` must both survive the switch rather
    /// than collapse into the plain array form.
    #[test]
    fn manifest_edits_keep_workspaces_keys_the_yaml_does_not_supply() {
        let m = plan_migration(&src(json!({ "packages": ["apps/*", "libs/*"] }))).unwrap();
        let mut obj = src(json!({
            "name": "mono",
            "workspaces": {
                "packages": ["apps/*"],
                "catalog": { "react": "^18.0.0" },
                "nohoist": ["**/react-native"]
            }
        }));
        apply_manifest_edits(&mut obj, &m, None, "0.1.0");
        assert_eq!(
            obj.get("workspaces"),
            Some(&json!({
                "packages": ["apps/*", "libs/*"],
                "catalog": { "react": "^18.0.0" },
                "nohoist": ["**/react-native"]
            })),
            "yaml membership replaces `packages`; everything else is kept"
        );

        // A yaml catalog replaces the manifest's, says so, and still keeps
        // the key the yaml does not own.
        let m = plan_migration(&src(json!({ "catalog": { "react": "^19.0.0" } }))).unwrap();
        let mut obj = src(json!({
            "name": "mono",
            "workspaces": {
                "packages": ["apps/*"],
                "catalog": { "react": "^18.0.0" },
                "nohoist": ["**/react-native"]
            }
        }));
        let notes = apply_manifest_edits(&mut obj, &m, None, "0.1.0");
        assert_eq!(
            obj.get("workspaces"),
            Some(&json!({
                "packages": ["apps/*"],
                "catalog": { "react": "^19.0.0" },
                "nohoist": ["**/react-native"]
            }))
        );
        assert!(
            notes.iter().any(|n| n.contains("workspaces.catalog")),
            "the replaced catalog must be named: {notes:?}"
        );
    }

    #[test]
    fn npmrc_append_skips_existing_keys_in_either_spelling() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".npmrc"),
            "nodeLinker=isolated\npublic-hoist-pattern[]=*eslint*\n",
        )
        .unwrap();
        let edits = append_npmrc(
            dir.path(),
            &[
                ("node-linker".into(), "hoisted".into()),
                ("public-hoist-pattern".into(), "*".into()),
                ("store-dir".into(), "/tmp/store".into()),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            edits.kept,
            vec!["node-linker", "public-hoist-pattern"],
            "camel spelling must match kebab key, and a `key[]` list the key"
        );
        assert_eq!(edits.added, vec!["store-dir=/tmp/store"]);
        let body = std::fs::read_to_string(dir.path().join(".npmrc")).unwrap();
        assert!(
            body.contains("public-hoist-pattern[]=*eslint*\nstore-dir=/tmp/store\n"),
            "{body}"
        );

        // A key inside a `[section]` is no setting: it doesn't count as set,
        // and the migrated line goes above the section.
        std::fs::write(dir.path().join(".npmrc"), "a=1\n[meta]\nnode-linker=x\n").unwrap();
        let hoisted = [("node-linker".into(), "hoisted".into())];
        let edits = append_npmrc(dir.path(), &hoisted, &[]).unwrap();
        assert_eq!(edits.added, vec!["node-linker=hoisted"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".npmrc")).unwrap(),
            "a=1\nnode-linker=hoisted\n[meta]\nnode-linker=x\n"
        );

        // pnpm went by the yaml here, whatever the file says.
        std::fs::write(dir.path().join(".npmrc"), "https-proxy=http://old/\na=1\n").unwrap();
        let proxy = [("https-proxy".into(), "http://new/".into())];
        let outranking = [("httpsProxy".into(), "http://new/".into())];
        let edits = append_npmrc(dir.path(), &proxy, &outranking).unwrap();
        assert_eq!(edits.replaced, vec!["https-proxy=http://new/"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".npmrc")).unwrap(),
            "https-proxy=http://new/\na=1\n"
        );
    }

    /// An `.npmrc` that exists but cannot be read as UTF-8 (a Windows shell
    /// redirect writes UTF-16) must stop the append; reading it as empty would
    /// replace the user's file with the migrated lines.
    #[test]
    fn npmrc_append_refuses_an_unreadable_npmrc_rather_than_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let utf16 = b"\xff\xfer\x00e\x00g\x00=\x00x\x00\n\x00";
        std::fs::write(dir.path().join(".npmrc"), utf16).unwrap();
        let hoisted = [("node-linker".into(), "hoisted".into())];
        let result = append_npmrc(dir.path(), &hoisted, &[]);
        assert!(result.is_err(), "an unreadable .npmrc must be an error");
        assert_eq!(
            std::fs::read(dir.path().join(".npmrc")).unwrap(),
            utf16,
            "the existing .npmrc must be left byte-for-byte untouched"
        );
    }

    #[test]
    fn a_bun_workspaces_top_level_catalogs_move_into_workspaces() {
        let catalog = json!({ "react": "^19.0.0" });
        for (workspaces, nested) in [
            (
                json!(["a"]),
                json!({ "packages": ["a"], "catalog": catalog }),
            ),
            (json!("a"), json!({ "packages": ["a"], "catalog": catalog })),
            (
                json!({ "packages": ["a"], "nohoist": ["b"] }),
                json!({ "packages": ["a"], "nohoist": ["b"], "catalog": catalog }),
            ),
        ] {
            let mut obj = src(json!({ "workspaces": workspaces, "catalog": catalog }));
            assert!(nest_bun_catalogs(&mut obj));
            assert_eq!(Value::Object(obj), json!({ "workspaces": nested }));
        }
        // Bun reads neither of these.
        for ignored in [
            json!({ "catalog": catalog }),
            json!({ "workspaces": { "packages": [], "catalogs": {} }, "catalog": catalog }),
        ] {
            let mut obj = src(ignored.clone());
            assert!(!nest_bun_catalogs(&mut obj));
            assert_eq!(Value::Object(obj), ignored);
        }
    }

    #[test]
    fn leaving_pnpm_moves_the_workspace_into_package_json() {
        let with = |rest: &str| format!("packages:\n  - 'packages/*'\n{rest}");
        let (catalog, settings) = (
            "catalog:\n  ms: ^2.0.0\n",
            "# trusted\nonlyBuiltDependencies: [esbuild]\n",
        );
        let listed = json!(["packages/*"]);
        for (target, yaml, before, after, left) in [
            ("npm", with(""), Value::Null, listed.clone(), None),
            (
                "npm",
                with(settings),
                json!(["libs/*"]),
                listed.clone(),
                Some(settings),
            ),
            (
                "yarn",
                with(catalog),
                Value::Null,
                listed.clone(),
                Some(catalog),
            ),
            (
                "yarn",
                with(""),
                json!({"nohoist": ["**/ms"]}),
                json!({"nohoist": ["**/ms"], "packages": listed}),
                None,
            ),
            (
                "bun",
                with(catalog),
                Value::Null,
                json!({"packages": listed, "catalog": {"ms": "^2.0.0"}}),
                None,
            ),
            // Neither names a project, and then `workspaces` has none either.
            (
                "npm",
                "packages: ['.']\n".into(),
                json!(["libs/*"]),
                Value::Null,
                None,
            ),
            (
                "bun",
                settings.into(),
                json!({"packages": ["libs/*"], "nohoist": ["**/ms"]}),
                json!({"nohoist": ["**/ms"]}),
                Some(settings),
            ),
            (
                "bun",
                settings.into(),
                Value::Null,
                Value::Null,
                Some(settings),
            ),
            (
                "npm",
                "packages: ['.']\n".into(),
                Value::Null,
                Value::Null,
                None,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (manifest, file) = ("package.json", "pnpm-workspace.yaml");
            let mut package = json!({"name": "root"});
            if !before.is_null() {
                package["workspaces"] = before;
            }
            std::fs::write(dir.path().join(manifest), package.to_string()).unwrap();
            std::fs::write(dir.path().join(file), &yaml).unwrap();
            let workspace = WorkspaceMove::plan(dir.path(), target).unwrap().unwrap();
            workspace.write_manifest(dir.path()).unwrap();
            workspace.clear_yaml(dir.path(), target, &[]).unwrap();
            let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).ok();
            let package: Value = serde_json::from_str(&read(manifest).unwrap()).unwrap();
            assert_eq!(package["workspaces"], after, "{target}, {yaml}");
            let kept = read(file);
            assert_eq!(
                kept.as_deref().map(str::trim),
                left.map(str::trim),
                "{target}, {yaml}"
            );
        }
    }

    #[test]
    fn a_listed_folder_that_is_no_project_is_left_out_for_bun() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("app/package.json", "{}");
        write("scripts/build.js", "");
        std::fs::create_dir(dir.path().join("submodule")).unwrap();
        let listed = json!([
            ".",
            "app",
            "gone",
            "scripts",
            "submodule",
            "libs/*",
            "!libs/old"
        ]);
        let left = json!([".", "app", "submodule", "libs/*", "!libs/old"]);
        for (before, after) in [
            (listed.clone(), left.clone()),
            (
                json!({ "packages": listed, "nohoist": ["**/ms"] }),
                json!({ "packages": left, "nohoist": ["**/ms"] }),
            ),
            (Value::Null, Value::Null),
        ] {
            let package = json!({ "name": "root", "workspaces": before });
            write("package.json", &package.to_string());
            leave_out_missing_projects(dir.path()).unwrap();
            let package = std::fs::read_to_string(dir.path().join("package.json")).unwrap();
            let package: Value = serde_json::from_str(&package).unwrap();
            assert_eq!(package["workspaces"], after);
        }
    }

    #[test]
    fn regenerate_reverses_the_migration_into_a_fresh_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            serde_json::to_string_pretty(&json!({
                "name": "app",
                "packageManager": "nub@0.1.0",
                "workspaces": { "packages": ["packages/*"], "catalog": { "react": "^18.0.0" } },
                "overrides": { "lodash": "4.17.21" },
                "allowScripts": { "esbuild": true, "fsevents": false }
            }))
            .unwrap(),
        )
        .unwrap();

        let lines = regenerate_workspace_yaml(dir.path()).unwrap();
        assert!(!lines.is_empty());

        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(yaml["packages"][0], "packages/*");
        assert_eq!(yaml["catalog"]["react"], "^18.0.0");
        assert_eq!(yaml["overrides"]["lodash"], "4.17.21");
        // The map is renamed on the way out: nub's neutral `allowScripts`
        // lands under pnpm's own `allowBuilds` key in the yaml.
        assert_eq!(yaml["allowBuilds"]["esbuild"], true);

        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        for key in ["workspaces", "overrides", "allowScripts"] {
            assert!(
                manifest.get(key).is_none(),
                "{key} must move back into the yaml"
            );
        }

        // Idempotent rerun: nothing left to move.
        assert!(regenerate_workspace_yaml(dir.path()).unwrap().is_empty());
    }

    /// A setting already in the yaml is rewritten as it was, a number as a
    /// number under the serde_json `arbitrary_precision` every build has.
    #[test]
    fn regenerate_keeps_a_numeric_setting_a_number() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            json!({ "name": "app", "workspaces": ["packages/*"] }).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pnpm-workspace.yaml"),
            "minimumReleaseAge: 1440\n",
        )
        .unwrap();

        regenerate_workspace_yaml(dir.path()).unwrap();

        let text = std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap();
        let yaml: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(yaml["minimumReleaseAge"], 1440, "{text}");
        assert_eq!(yaml["packages"][0], "packages/*", "{text}");
    }

    #[test]
    fn regenerate_takes_the_catalogs_of_a_yarn_project() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        std::fs::write(file("package.json"), r#"{ "name": "app" }"#).unwrap();
        let yarnrc = "# flat\nnodeLinker: node-modules\ncatalog:\n  react: ^18.0.0\n";
        std::fs::write(file(".yarnrc.yml"), yarnrc).unwrap();

        let lines = regenerate_workspace_yaml(dir.path()).unwrap();
        assert_eq!(lines, ["pnpm-workspace.yaml: written (catalog)"]);
        remove_yarnrc_catalogs(dir.path(), "pnpm-workspace.yaml").unwrap();
        let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
        assert_eq!(read("pnpm-workspace.yaml"), "catalog:\n  react: ^18.0.0\n");
        assert_eq!(read(".yarnrc.yml"), "# flat\nnodeLinker: node-modules\n");
        assert!(regenerate_workspace_yaml(dir.path()).unwrap().is_empty());
    }

    /// `catalog` and `catalogs.default` are one catalog, which pnpm refuses to
    /// read from two places, and bun reads the top-level ones only while
    /// `workspaces` has none.
    #[test]
    fn a_default_catalog_that_is_there_already_takes_in_yarns() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
        let yarnrc = "catalog:\n  react: ^18.0.0\n  vue: ^2.0.0\n";

        std::fs::write(file("package.json"), r#"{ "name": "app" }"#).unwrap();
        std::fs::write(file(".yarnrc.yml"), yarnrc).unwrap();
        let named = "catalogs:\n  default:\n    vue: ^3.0.0\n";
        std::fs::write(file("pnpm-workspace.yaml"), named).unwrap();
        regenerate_workspace_yaml(dir.path()).unwrap();
        assert_eq!(
            read("pnpm-workspace.yaml"),
            "catalogs:\n  default:\n    vue: ^3.0.0\n    react: ^18.0.0\n"
        );

        let manifest = json!({ "workspaces": ["a"], "catalog": { "vue": "^3.0.0" } });
        std::fs::write(file("package.json"), manifest.to_string()).unwrap();
        std::fs::write(file(".yarnrc.yml"), yarnrc).unwrap();
        add_yarnrc_catalogs_to_manifest(dir.path(), true).unwrap();
        let moved: Value = serde_json::from_str(&read("package.json")).unwrap();
        let catalog = json!({ "vue": "^3.0.0", "react": "^18.0.0" });
        assert_eq!(
            moved,
            json!({ "workspaces": { "packages": ["a"], "catalog": catalog } })
        );
    }

    #[test]
    fn a_switch_leaves_one_default_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
        let (plain, named) = (
            json!({ "a": "1" }),
            json!({ "default": { "a": "2" }, "x": { "a": "3" } }),
        );
        // The yaml's name for it stays, and the range from package.json counts.
        for (workspaces, yaml, want) in [
            (
                json!({ "catalog": plain }),
                "catalogs:\n  default:\n    a: \"0\"\n    b: \"0\"\n",
                json!({ "catalogs": { "default": { "a": "1", "b": "0" } } }),
            ),
            (
                json!({ "catalogs": named }),
                "catalog:\n  a: \"0\"\n  b: \"0\"\n",
                json!({ "catalog": { "a": "2", "b": "0" }, "catalogs": { "x": { "a": "3" } } }),
            ),
            (
                json!({ "catalog": { "a": "1", "b": "1" }, "catalogs": named }),
                "",
                json!({ "catalog": { "a": "2", "b": "1" }, "catalogs": { "x": { "a": "3" } } }),
            ),
        ] {
            let manifest = json!({ "workspaces": workspaces });
            std::fs::write(file("package.json"), manifest.to_string()).unwrap();
            std::fs::write(file("pnpm-workspace.yaml"), yaml).unwrap();
            regenerate_workspace_yaml(dir.path()).unwrap();
            let after: Value = serde_yaml::from_str(&read("pnpm-workspace.yaml")).unwrap();
            assert_eq!(after, want, "{workspaces} and {yaml:?}");
        }

        // On the way from pnpm, the yaml's replaces the one in package.json.
        for (settings, there, want) in [
            (
                json!({ "catalog": plain }),
                json!({ "catalogs": named }),
                json!({ "catalog": plain, "catalogs": { "x": { "a": "3" } } }),
            ),
            (
                json!({ "catalogs": named }),
                json!({ "catalog": plain }),
                json!({ "catalogs": named }),
            ),
        ] {
            let mut manifest = src(json!({ "workspaces": there }));
            let migration = plan_migration(&src(settings)).unwrap();
            set_workspaces(&mut manifest, &migration, &mut Vec::new());
            assert_eq!(manifest["workspaces"], want);
        }
    }

    #[test]
    fn regenerate_adds_to_a_yaml_that_includes_other_files() {
        // What the yaml may hold depends on the pnpm a sibling test declared.
        let _guard = crate::pm_engine::EngineGuard::take();
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let manifest = json!({
            "workspaces": {
                "catalog": { "vue": "^3.0.0" },
                "catalogs": { "web": { "vue": "^3.0.0" } },
            },
            "overrides": { "a": "1.0.0" },
            "allowScripts": { "b": true },
        });
        std::fs::write(file("package.json"), manifest.to_string()).unwrap();
        let yaml = "# settings\ninclude:\n  ./versions.yaml: [catalog, catalogs.old]\npermissions:\n  c:\n    build: false\n";
        std::fs::write(file("pnpm-workspace.yaml"), yaml).unwrap();
        let versions =
            "# versions\ncatalog:\n  react: ^18.0.0\ncatalogs:\n  old:\n    vue: ^2.0.0\n";
        std::fs::write(file("versions.yaml"), versions).unwrap();

        regenerate_workspace_yaml(dir.path()).unwrap();
        let read = |name: &str| std::fs::read_to_string(file(name)).unwrap();
        assert_eq!(
            read("pnpm-workspace.yaml"),
            format!(
                "{yaml}  b:\n    build: true\ncatalogs:\n  web:\n    vue: ^3.0.0\noverrides:\n  a: 1.0.0\n"
            )
        );
        // The included file has the default catalog, so its new entry goes there.
        let entry = "  react: ^18.0.0\n";
        assert_eq!(
            read("versions.yaml"),
            versions.replace(entry, &format!("{entry}  vue: ^3.0.0\n"))
        );
    }

    #[test]
    fn regenerate_keeps_the_workspaces_keys_it_does_not_move() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            serde_json::to_string_pretty(&json!({
                "name": "app",
                "workspaces": { "packages": ["packages/*"], "nohoist": ["**/react-native"] }
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(!regenerate_workspace_yaml(dir.path()).unwrap().is_empty());

        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest.get("workspaces"),
            Some(&json!({ "nohoist": ["**/react-native"] }))
        );
        assert!(regenerate_workspace_yaml(dir.path()).unwrap().is_empty());
    }

    /// A project that predates the `allowBuilds` → `allowScripts` rename can
    /// reach `nub pm use pnpm` directly: that command builds no install
    /// session, so the rename refusal never runs. The legacy map must still
    /// migrate, or the switch strands the whole build policy at a root key
    /// pnpm does not read.
    #[test]
    fn regenerate_migrates_a_pre_cutover_allow_builds_map() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            serde_json::to_string_pretty(&json!({
                "name": "app",
                "packageManager": "nub@0.1.0",
                "allowBuilds": { "esbuild": true, "fsevents": false }
            }))
            .unwrap(),
        )
        .unwrap();

        let lines = regenerate_workspace_yaml(dir.path()).unwrap();
        assert!(
            !lines.is_empty(),
            "the legacy map must be migrated, not skipped"
        );

        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(yaml["allowBuilds"]["esbuild"], true);
        assert_eq!(
            yaml["allowBuilds"]["fsevents"], false,
            "a denial must survive the switch — losing it runs a script the project refused"
        );

        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert!(
            manifest.get("allowBuilds").is_none(),
            "the legacy key must not be left behind as a duplicate"
        );
    }

    /// A manifest can carry both spellings — the rename refusal guards only the
    /// paths that build an install session, and this is not one. Choosing one
    /// map wholesale would drop the other's entries, and the entry that matters
    /// is the denial: `fsevents: false` in the stale map against `true` in the
    /// new one has to reach pnpm as `false`, or the switch runs a script the
    /// project refused.
    #[test]
    fn regenerate_folds_both_allow_spellings_with_the_denial_winning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            serde_json::to_string_pretty(&json!({
                "name": "app",
                "packageManager": "nub@0.1.0",
                "allowScripts": { "esbuild": true, "fsevents": true, "sharp": true },
                "allowBuilds": { "fsevents": false, "canvas": false, "sharp": true }
            }))
            .unwrap(),
        )
        .unwrap();

        regenerate_workspace_yaml(dir.path()).unwrap();

        let yaml: serde_yaml::Value = serde_yaml::from_str(
            &std::fs::read_to_string(dir.path().join("pnpm-workspace.yaml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            yaml["allowBuilds"]["fsevents"], false,
            "a denial in the stale map must beat an allow in the new one"
        );
        assert_eq!(
            yaml["allowBuilds"]["esbuild"], true,
            "an entry only the new map carries must survive"
        );
        assert_eq!(
            yaml["allowBuilds"]["canvas"], false,
            "an entry only the stale map carries must survive"
        );
        assert_eq!(yaml["allowBuilds"]["sharp"], true);

        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("package.json")).unwrap(),
        )
        .unwrap();
        for key in ["allowScripts", "allowBuilds"] {
            assert!(
                manifest.get(key).is_none(),
                "{key} must not be left behind once folded into the yaml"
            );
        }
    }

    #[test]
    fn merged_source_pnpm_ns_wins_wholesale_for_v9_v10() {
        // pnpm 9/10: a `package.json#pnpm.overrides` block REPLACES the yaml
        // `overrides` block wholesale — the yaml-only `is-even` key is dropped,
        // matching real pnpm 10 (the second-pass re-read drops the yaml block).
        let yaml = src(json!({ "overrides": { "is-even": "1.0.0" } }));
        let ns = src(json!({ "overrides": { "is-odd": "2.0.0" } }));
        let (merged, notes) = merged_source(Some(&yaml), Some(&ns), VocabPrecedence::PnpmNsWins);
        assert_eq!(
            merged.get("overrides"),
            Some(&json!({ "is-odd": "2.0.0" })),
            "pnpm 9/10: package.json#pnpm.overrides replaces the yaml block wholesale"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("package.json value migrated") && n.contains("overrides")),
            "the wholesale replacement must be named in the summary: {notes:?}"
        );
    }

    #[test]
    fn merged_source_yaml_wins_for_v11() {
        // pnpm 11 deprecated the pnpm.* namespace, so the yaml is the live value.
        let yaml = src(json!({ "overrides": { "is-even": "1.0.0" } }));
        let ns = src(json!({ "overrides": { "is-odd": "2.0.0" } }));
        let (merged, notes) = merged_source(Some(&yaml), Some(&ns), VocabPrecedence::YamlWins);
        assert_eq!(
            merged.get("overrides"),
            Some(&json!({ "is-even": "1.0.0" })),
            "pnpm 11: the pnpm-workspace.yaml value wins"
        );
        assert!(
            notes.iter().any(|n| n.contains("yaml value migrated")),
            "{notes:?}"
        );
    }

    #[test]
    fn merged_source_unions_disjoint_keys_on_either_precedence() {
        // The flip governs only DUPLICATE keys; a key in just one home migrates
        // on both precedences, with no conflict note.
        let yaml = src(json!({ "packages": ["pkg/*"] }));
        let ns = src(json!({ "overrides": { "lodash": "4.17.21" } }));
        for precedence in [VocabPrecedence::PnpmNsWins, VocabPrecedence::YamlWins] {
            let (merged, notes) = merged_source(Some(&yaml), Some(&ns), precedence);
            assert_eq!(merged.get("packages"), Some(&json!(["pkg/*"])));
            assert_eq!(
                merged.get("overrides"),
                Some(&json!({ "lodash": "4.17.21" }))
            );
            assert!(notes.is_empty(), "disjoint keys produce no note: {notes:?}");
        }
    }

    #[test]
    fn vocab_precedence_keys_on_the_declared_pnpm_major() {
        let precedence_for = |pm: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            let mut manifest = json!({ "name": "app" });
            if let Some(pm) = pm {
                manifest["packageManager"] = json!(pm);
            }
            std::fs::write(
                dir.path().join("package.json"),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            pnpm_vocab_precedence(dir.path())
        };

        assert_eq!(
            precedence_for(Some("pnpm@10.34.3")),
            VocabPrecedence::PnpmNsWins,
            "pnpm 10 → package.json#pnpm.* wins"
        );
        assert_eq!(
            precedence_for(Some("pnpm@11.9.0")),
            VocabPrecedence::YamlWins,
            "pnpm 11 → yaml wins"
        );
        assert_eq!(
            precedence_for(Some("pnpm@9.15.9")),
            VocabPrecedence::PnpmNsWins,
            "pnpm 9 → package.json#pnpm.* wins"
        );
        // No declaration: the pnpm lock is v9.0 across all majors and can't
        // disambiguate, so default to the dominant v9/v10 model.
        assert_eq!(
            precedence_for(None),
            VocabPrecedence::PnpmNsWins,
            "undeclared major → v9/v10 default"
        );
    }
}
