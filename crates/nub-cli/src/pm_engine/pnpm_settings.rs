//! Where each pnpm reads a project's settings, and the move there on `nub pm use pnpm`.
//!
//! Up to 10.4 a setting is in `.npmrc`, or in the `pnpm` object of `package.json` if it
//! is one of [`PNPM_MANIFEST_SETTINGS`]. pnpm 10.5 began to read those from
//! `pnpm-workspace.yaml` too, 10.6 almost every other setting, and pnpm 11 reads them from
//! nowhere else. An install goes by the same table, [`pnpm_yaml_since`]. A switch that leaves
//! one in another file turns it off without a word.
// @lat: [[research/pnpm-settings-files]]

use std::path::Path;

use anyhow::{Context, Result};
use aube_settings::meta;
use aube_util::{PNPM_MANIFEST_SETTINGS, PnpmRelease as Release, pnpm_yaml_since};
use serde_json::{Map, Value, json};

use super::present;
use super::store_config_family::npmrc_replace;
use super::use_nub::{
    ENGINE_UNSUPPORTED, NPMRC_KEYS, WARN_TAIL, fill_in, fold_build_lists, not_in_pnpm, npmrc_value,
    overrides_for_pnpm, read_workspace_yaml, to_kebab_case,
};

/// An edit of `.npmrc`: the keys whose lines go, and the lines in their place.
type NpmrcEdit = (Vec<String>, Vec<(String, String)>);

/// pnpm 10's lists of the packages whose builds may run, and of those that may not. pnpm 11
/// has `allowBuilds` alone.
const BUILD_LISTS: &[&str] = &[
    "onlyBuiltDependencies",
    "neverBuiltDependencies",
    "ignoredBuiltDependencies",
];

/// The settings about builds, except the one for all of them, that the pnpm of the project
/// at `root` has. The list of denials counts before pnpm has it too: [`SettingsMove`] leaves
/// it there for Nub.
pub(super) fn build_settings_of(root: &Path) -> impl Iterator<Item = &'static str> {
    let pnpm = nub_core::pm::resolve::declared_pm_version(root, "pnpm");
    let pnpm = pnpm.map(|version| Pnpm::of(&version));
    let settings = ["allowBuilds", "onlyBuiltDependenciesFile"];
    let settings = BUILD_LISTS.iter().copied().chain(settings);
    settings.filter(move |name| {
        let is_early = |pnpm: Pnpm| *name == "ignoredBuiltDependencies" && pnpm.0 < (10, 1, 0);
        pnpm.is_none_or(|pnpm| pnpm.has(name) || is_early(pnpm))
    })
}

/// The rest of what pnpm 10 reads from `pnpm-workspace.yaml` and not from `.npmrc`.
const YAML_ONLY: &[&str] = &["cleanupUnusedCatalogs", "httpProxy", "maxSockets"];

/// What pnpm 11 and later refuse to take from a project.
const MACHINE_SETTINGS: &[&str] = &[
    "configDir",
    "globalBinDir",
    "globalDir",
    "npmrcAuthFile",
    "otp",
    "scope",
    "stateDir",
];

/// What pnpm 11 and later take from a project alone: `pnpm config set --global` refuses
/// these.
const PROJECT_ONLY: &[&str] = &[
    "addMissingPeerTypes",
    "autoDedupe",
    "autoInstallPeers",
    "catalogMode",
    "catalogPrune",
    "cleanupUnusedCatalogs",
    "dedupeDirectDeps",
    "dedupeInjectedDeps",
    "dedupePeerDependents",
    "dedupePeers",
    "deployAllFiles",
    "frozenLockfile",
    "gitBranchLockfile",
    "ignoreCompatibilityDb",
    "ignorePnpmfile",
    "ignoredOptionalDependencies",
    "injectWorkspacePackages",
    "linkWorkspacePackages",
    "lockfile",
    "lockfileDir",
    "lockfileIncludeTarballUrl",
    "managePackageManagerVersions",
    "mergeGitBranchLockfiles",
    "mergeGitBranchLockfilesBranchPattern",
    "peersSuffixMaxLength",
    "pnpmfile",
    "preferWorkspacePackages",
    "recursiveInstall",
    "requiredScripts",
    "resolvePeersFromWorkspaceRoot",
    "runtimeOnFail",
    "saveCatalogName",
    "saveTypes",
    "saveWorkspaceProtocol",
    "sharedWorkspaceLockfile",
    "skipManifestObfuscation",
    "strictPeerDependencies",
    "strictStorePkgContentCheck",
];

/// Whether pnpm 11 or later takes `setting` from its global `config.yaml` by its name, for
/// an install under nub to read there too. The layout, which nub takes from no file of
/// pnpm's, isn't this function's to answer.
pub(super) fn settable_globally(setting: &meta::SettingMeta) -> bool {
    let mut keys = setting.workspace_yaml_keys.iter();
    keys.any(|key| !key.contains('.'))
        && !setting.not_in_pnpm
        && !PROJECT_ONLY.contains(&setting.name)
}

/// The release that brought each setting younger than pnpm 9.0.0: the first whose
/// program has the name, among all releases.
const SINCE: &[(&str, Release)] = &[
    ("virtualStoreDirMaxLength", (9, 1, 0)),
    ("peersSuffixMaxLength", (9, 3, 0)),
    ("strictStorePkgContentCheck", (9, 4, 0)),
    ("executionEnv", (9, 6, 0)),
    ("configDependencies", (10, 0, 0)),
    ("injectWorkspacePackages", (10, 0, 0)),
    ("verifyDepsBeforeRun", (10, 0, 0)),
    ("ignoredBuiltDependencies", (10, 1, 0)),
    ("optimisticRepeatInstall", (10, 1, 0)),
    ("strictDepBuilds", (10, 3, 0)),
    ("syncInjectedDepsAfterScripts", (10, 5, 0)),
    ("allowUnusedPatches", (10, 7, 0)),
    ("ignorePatchFailures", (10, 7, 0)),
    ("dangerouslyAllowAllBuilds", (10, 9, 0)),
    ("catalogMode", (10, 12, 0)),
    ("ci", (10, 12, 0)),
    ("enableGlobalVirtualStore", (10, 12, 0)),
    ("saveCatalogName", (10, 12, 0)),
    ("cleanupUnusedCatalogs", (10, 15, 0)),
    ("minimumReleaseAge", (10, 16, 0)),
    ("minimumReleaseAgeExclude", (10, 16, 0)),
    ("fetchMinSpeedKiBps", (10, 18, 0)),
    ("fetchWarnTimeoutMs", (10, 18, 0)),
    ("trustPolicy", (10, 21, 0)),
    ("trustPolicyExclude", (10, 22, 0)),
    ("allowBuilds", (10, 26, 0)),
    ("blockExoticSubdeps", (10, 26, 0)),
    ("trustPolicyIgnoreAfter", (10, 27, 0)),
    ("dedupePeers", (10, 33, 0)),
    ("minimumReleaseAgeIgnoreMissingTime", (11, 0, 0)),
    ("minimumReleaseAgeStrict", (11, 0, 0)),
    ("nodeDownloadMirrors", (11, 0, 0)),
    ("npmrcAuthFile", (11, 0, 0)),
    ("pmOnFail", (11, 0, 0)),
    ("runtimeOnFail", (11, 0, 0)),
    ("virtualStoreOnly", (11, 0, 0)),
    ("namedRegistries", (11, 1, 0)),
    ("trustLockfile", (11, 3, 0)),
    ("saveTypes", (12, 0, 0)),
];

/// The release that stopped reading each of these.
const UNTIL: &[(&str, Release)] = &[
    ("allowNonAppliedPatches", (11, 0, 0)),
    ("ignorePatchFailures", (11, 0, 0)),
    ("managePackageManagerVersions", (11, 0, 0)),
    ("neverBuiltDependencies", (11, 0, 0)),
    ("onlyBuiltDependencies", (11, 0, 0)),
    ("onlyBuiltDependenciesFile", (11, 0, 0)),
    ("ignoredBuiltDependencies", (11, 0, 0)),
    ("packageManagerStrict", (11, 0, 0)),
    ("packageManagerStrictVersion", (11, 0, 0)),
    ("useNodeVersion", (11, 0, 0)),
    ("ci", (12, 0, 0)),
    ("depth", (12, 0, 0)),
    ("npmPath", (12, 0, 0)),
    ("umask", (12, 0, 0)),
];

/// The settings that say where a request goes. Every pnpm that reads the yaml drops one of
/// them that a `${VAR}` stands in, since a file in the repository may not choose that.
const REQUEST_SETTINGS: &[&str] = &[
    "httpProxy",
    "httpsProxy",
    "noProxy",
    "pnprServer",
    "proxy",
    "registry",
    "userAgent",
];

/// The first pnpm that stops on a setting it doesn't know in the yaml of a project that pins
/// a release it satisfies. An earlier one warns and goes on.
const REFUSES_UNKNOWN: Release = (12, 0, 0);

/// npm's spelling of two settings that pnpm's yaml has in camel case.
const RESPELLED: &[(&str, &str)] = &[("maxsockets", "maxSockets"), ("noproxy", "noProxy")];

/// Which of these settings the other package managers read from `.npmrc` themselves.
const NPM_READS: &[&str] = &[
    "access",
    "color",
    "depth",
    "engineStrict",
    "fetchRetries",
    "fetchRetryFactor",
    "fetchRetryMaxtimeout",
    "fetchRetryMintimeout",
    "fetchTimeout",
    "ignoreScripts",
    "includeWorkspaceRoot",
    "loglevel",
    "maxSockets",
    "nodeOptions",
    "noProxy",
    "offline",
    "otp",
    "preferOffline",
    "production",
    "provenance",
    "saveExact",
    "savePrefix",
    "scope",
    "scriptShell",
    "tag",
    "umask",
    "updateNotifier",
    "userAgent",
];
const YARN_READS: &[&str] = &[
    "childConcurrency",
    "ignoreScripts",
    "networkConcurrency",
    "noProxy",
    "otp",
    "production",
    "saveExact",
    "savePrefix",
    "scriptShell",
    "userAgent",
];
const BUN_READS: &[&str] = &[
    "hoistPattern",
    "ignoreScripts",
    "linkWorkspacePackages",
    "nodeLinker",
    "noProxy",
    "provenance",
    "publicHoistPattern",
    "saveExact",
];

/// The file a setting is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Home {
    Yaml,
    Manifest,
    Npmrc,
}

impl Home {
    fn file(self) -> &'static str {
        match self {
            Self::Yaml => "pnpm-workspace.yaml",
            Self::Manifest => "package.json#pnpm",
            Self::Npmrc => ".npmrc",
        }
    }
}

/// One release of pnpm, by what it reads.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pnpm(Release);

impl Pnpm {
    /// A range names no release, and reads as the newest.
    fn of(version: &str) -> Self {
        let version = node_semver::Version::parse(version);
        Self(version.map_or((u64::MAX, 0, 0), |it| (it.major, it.minor, it.patch)))
    }

    /// Whether this pnpm takes settings from `package.json`, and all of them from `.npmrc`.
    fn reads_manifest(self) -> bool {
        self.0 < (11, 0, 0)
    }

    /// Whether a project of this pnpm reads the setting. One that no pnpm has, Nub reads
    /// under every release.
    fn has(self, name: &str) -> bool {
        let release = |of: &[(&str, Release)]| of.iter().find(|(it, _)| *it == name).map(|it| it.1);
        release(SINCE).is_none_or(|since| self.0 >= since)
            && release(UNTIL).is_none_or(|until| self.0 < until)
    }

    /// Whether this pnpm finds the setting in `.npmrc`, or Nub does for one that no pnpm
    /// has. A map has no form there.
    fn reads_npmrc(self, name: &str, value: &Value) -> bool {
        match name {
            "httpProxy" => self.0 >= (11, 0, 0),
            // pnpm 10 has this one in both.
            "onlyBuiltDependencies" => self.reads_manifest(),
            _ if not_in_pnpm(name) => !value.is_object(),
            _ => {
                let elsewhere = PNPM_MANIFEST_SETTINGS.contains(&name) || YAML_ONLY.contains(&name);
                self.reads_manifest() && !elsewhere && !value.is_object()
            }
        }
    }

    /// The file this pnpm reads the setting from, `None` where it reads it from none. One
    /// that only Nub has goes to `.npmrc`, which Nub reads it from under every pnpm, and
    /// out of the yaml, where pnpm 12 refuses a setting it doesn't know once the project
    /// pins it. A map has no form in `.npmrc`, so it stays in the yaml.
    fn home(self, name: &str, value: &Value) -> Option<Home> {
        if not_in_pnpm(name) {
            let yaml = meta::find(name).is_some_and(|it| !it.workspace_yaml_keys.is_empty());
            return match value.is_object() {
                false => Some(Home::Npmrc),
                true => yaml.then_some(Home::Yaml),
            };
        }
        let manifest = PNPM_MANIFEST_SETTINGS.contains(&name);
        if !self.reads_manifest() {
            let mut until = UNTIL.iter();
            let dropped = until.any(|(it, until)| *it == name && self.0 >= *until);
            let home = !dropped && !MACHINE_SETTINGS.contains(&name);
            return home.then_some(Home::Yaml);
        }
        match (self.0 >= pnpm_yaml_since(name), manifest) {
            (true, _) => Some(Home::Yaml),
            (false, true) => Some(Home::Manifest),
            (false, false) => (!value.is_object()).then_some(Home::Npmrc),
        }
    }
}

/// The first pnpm that has the setting `name` and takes it from `pnpm-workspace.yaml`.
pub(super) fn first_in_yaml(name: &str) -> Release {
    let since = SINCE.iter().find(|(it, _)| *it == name);
    since
        .map_or((0, 0, 0), |it| it.1)
        .max(pnpm_yaml_since(name))
}

/// Whether pnpm takes a setting that is in both files from the yaml, where the project at
/// `root` has pnpm 10.6 or later. Nub, npm, Yarn and Bun read no `pnpm-workspace.yaml`.
pub(super) fn yaml_outranks_npmrc(root: &Path) -> bool {
    let pnpm = nub_core::pm::resolve::declared_pm_version(root, "pnpm");
    aube_util::engine_context().read_branded_pnpm_config
        && pnpm.is_none_or(|version| Pnpm::of(&version).0 >= (10, 6, 0))
}

/// Whether the setting that `.npmrc` spells `key` arranges `node_modules`, which Nub reads
/// from `.npmrc` alone.
pub(super) fn is_layout(key: &str) -> bool {
    let key = to_kebab_case(aube_settings::npmrc_base_key(key));
    meta::all().any(|it| it.layout && to_kebab_case(it.name) == key)
}

/// Why the value of a setting stays in `.npmrc`, which a project often keeps out of the
/// repository, rather than going to a file that is in it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Private {
    /// A login in an address.
    Login,
    /// A `${VAR}` that pnpm doesn't fill in there. It does in a plain string setting of the
    /// yaml, and not in a list or a map.
    Variable,
}

fn private(name: &str, value: &Value, home: Home) -> Option<Private> {
    fn texts<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => into.push(text),
            Value::Array(items) => items.iter().for_each(|it| texts(it, into)),
            Value::Object(map) => map.iter().for_each(|(key, it)| {
                into.push(key);
                texts(it, into);
            }),
            _ => {}
        }
    }
    let mut found = Vec::new();
    texts(value, &mut found);
    let proxy = matches!(name, "httpProxy" | "httpsProxy" | "proxy");
    let login = |text: &&str| match proxy {
        true => aube_util::url::proxy_without_login(text) != *text,
        false => url_login(text),
    };
    if found.iter().any(login) {
        return Some(Private::Login);
    }
    let expanded = home == Home::Yaml && value.is_string() && !REQUEST_SETTINGS.contains(&name);
    let variable = found.iter().any(|text| text.contains("${"));
    (variable && !expanded).then_some(Private::Variable)
}

/// Whether `text` is an address with a login in it, as `https://octocat:token@host/`.
fn url_login(text: &str) -> bool {
    let rest = text.split_once("://").map(|(_, rest)| rest);
    let Some(rest) = rest.or_else(|| text.strip_prefix("//")) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.contains('@')
}

/// The name that pnpm's yaml has for the setting under `key` in an `.npmrc`.
fn setting_name(key: &str) -> Option<&'static str> {
    if let Some((_, name)) = RESPELLED.iter().find(|(npm, _)| *npm == key) {
        return Some(name);
    }
    let kebab = to_kebab_case(key);
    let unsupported = ENGINE_UNSUPPORTED.iter().map(|(name, _)| name);
    let listed = (NPMRC_KEYS.iter().chain(WARN_TAIL))
        .chain(PNPM_MANIFEST_SETTINGS)
        .chain(unsupported)
        .chain(UNTIL.iter().map(|(name, _)| name));
    let found = listed.copied().find(|name| to_kebab_case(name) == kebab);
    // A setting of npm's alone, such as `before`, is nothing to pnpm.
    found.or_else(|| {
        let pnpm = |it: &&meta::SettingMeta| !it.workspace_yaml_keys.is_empty();
        let named =
            |it: &&meta::SettingMeta| !it.name.contains('.') && it.npmrc_keys.contains(&key);
        meta::all_unfiltered()
            .iter()
            .find(|it| named(it) && pnpm(it))
            .map(|it| it.name)
    })
}

fn kind_of(name: &str) -> Option<&'static str> {
    let mut settings = meta::all_unfiltered().iter();
    settings.find(|it| it.name == name).map(|it| it.type_)
}

/// A setting in the project's `.npmrc`.
#[derive(Debug)]
struct NpmrcSetting {
    name: &'static str,
    /// As the file spells it.
    keys: Vec<String>,
    value: Value,
    /// A list on one line, which pnpm takes for a single entry.
    one_line: bool,
}

/// The settings in an `.npmrc`, with the values that the engine context reads there.
/// Registries, credentials and the network keys are left out: every pnpm takes those from
/// `.npmrc`.
fn npmrc_settings(content: &str) -> Vec<NpmrcSetting> {
    let mut found: Vec<NpmrcSetting> = Vec::new();
    for (key, raw) in aube_settings::values::fold_npmrc_lists(aube_npmrc::entries(content)) {
        let base = aube_settings::npmrc_base_key(&key);
        let (head, entry) = match base.split_once('.') {
            Some((head, entry)) => (head, Some(camel_case(entry))),
            None => (base, None),
        };
        let Some(name) = setting_name(head) else {
            continue;
        };
        if name != "httpProxy" && aube_registry::config::is_pnpm11_npmrc_readable_key(base) {
            continue;
        }
        let full = entry.as_ref().map(|entry| format!("{name}.{entry}"));
        let full = full.as_deref().unwrap_or(name);
        let mut one_line = false;
        let mut value = if kind_of(full) == Some("list<string>") {
            let items = aube_settings::values::npmrc_list_items(full, &key, &raw);
            one_line = !key.ends_with("[]") && !items.is_empty() && items != [raw.as_str()];
            json!(items)
        } else if key.ends_with("[]") {
            json!([raw])
        } else {
            typed(full, &raw)
        };
        if let Some(entry) = entry {
            value = json!({ entry: value });
        }
        match found.iter_mut().find(|it| it.name == name) {
            None => found.push(NpmrcSetting {
                name,
                keys: vec![base.to_string()],
                value,
                one_line,
            }),
            Some(held) => {
                held.keys.push(base.to_string());
                held.one_line = one_line;
                match (&mut held.value, value) {
                    (Value::Object(held), Value::Object(entry)) => held.extend(entry),
                    (held, value) => *held = value,
                }
            }
        }
    }
    found
}

/// `ignore-dependencies` as the yaml spells it.
fn camel_case(kebab: &str) -> String {
    let mut words = kebab.split('-');
    let first = words.next().unwrap_or_default().to_string();
    words.fold(first, |name, word| {
        let mut letters = word.chars();
        let first = letters.next().map(|it| it.to_ascii_uppercase());
        name.chars().chain(first).chain(letters).collect()
    })
}

/// The value of an `.npmrc` line, which has only text, as the yaml writes it.
fn typed(name: &str, raw: &str) -> Value {
    if matches!(kind_of(name), Some("string" | "path" | "url")) {
        return raw.into();
    }
    match serde_json::from_str(raw) {
        Ok(Value::String(_)) | Err(_) => raw.into(),
        Ok(value) => value,
    }
}

/// `value` as the `.npmrc` lines that every pnpm reads: a list has one for each entry.
fn npmrc_lines(name: &str, value: &Value) -> Vec<(String, String)> {
    let key = to_kebab_case(name);
    match value {
        Value::Array(items) => {
            let line = |item| (format!("{key}[]"), npmrc_value(item));
            items.iter().map(line).collect()
        }
        value => vec![(key, npmrc_value(value))],
    }
}

fn read_npmrc(root: &Path) -> Result<String> {
    let path = root.join(".npmrc");
    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// What a project sets, by the rules of the package manager it still has. Read before the
/// pin changes, since the engine context follows it.
pub(crate) struct SettingsBefore {
    npmrc: Vec<NpmrcSetting>,
    /// A setting that is in both `.npmrc` and the yaml had its value from the yaml.
    yaml_wins: bool,
    /// `.npmrc` and the `pnpm` object in `package.json` held settings: under pnpm 11 they
    /// don't, and moving them would turn on what was off.
    files_read: bool,
    /// The same for the `resolutions` in `package.json`.
    resolutions_read: bool,
    is_pnpms: bool,
}

impl SettingsBefore {
    pub(crate) fn read(root: &Path) -> Result<Self> {
        let context = aube_util::engine_context();
        Ok(Self {
            npmrc: npmrc_settings(&read_npmrc(root)?),
            yaml_wins: yaml_outranks_npmrc(root),
            files_read: !context.read_branded_pnpm_config || context.pnpm_reads_manifest,
            resolutions_read: super::reads_resolutions(root),
            is_pnpms: context.read_branded_pnpm_config,
        })
    }

    /// Write the `resolutions` as `pnpm@<version>` reads them. pnpm 11 and later don't, so
    /// they join the `overrides`, where one of the same key wins as it did. What moves
    /// these to `pnpm-workspace.yaml` comes after. Returns the lines of the summary.
    pub(crate) fn settle_resolutions(&self, root: &Path, version: &str) -> Result<Vec<String>> {
        let stay = Pnpm::of(version).reads_manifest();
        let (mut lines, mut notes) = (Vec::new(), Vec::new());
        if !stay && !self.resolutions_read {
            return Ok(lines);
        }
        nub_core::pm::resolve::edit_root_manifest(root, |manifest| {
            let Some(Value::Object(declared)) = manifest.get("resolutions") else {
                return;
            };
            if declared.is_empty() {
                return;
            }
            let mut written = overrides_for_pnpm("resolutions", declared, &mut notes);
            if stay {
                if written.is_empty() {
                    manifest.shift_remove("resolutions");
                } else if written != *declared {
                    lines.push("package.json: resolutions written as pnpm reads them".into());
                    manifest.insert("resolutions".into(), Value::Object(written));
                }
                return;
            }
            let settings = match self.is_pnpms {
                true => {
                    let pnpm = manifest.entry("pnpm").or_insert_with(|| json!({}));
                    pnpm.as_object_mut()
                }
                false => Some(&mut *manifest),
            };
            let Some(settings) = settings else { return };
            if let Some(Value::Object(held)) = settings.get("overrides") {
                written.extend(held.clone());
            }
            if !written.is_empty() {
                settings.insert("overrides".into(), Value::Object(written));
                lines.push("package.json: resolutions moved to overrides".into());
            }
            manifest.shift_remove("resolutions");
        })?;
        lines.extend(notes);
        Ok(lines)
    }
}

/// The settings of a project on the way to `pnpm@<version>`, by the file they end up in.
pub(crate) struct SettingsMove {
    target: String,
    pnpm: Pnpm,
    yaml_before: Map<String, Value>,
    yaml: Map<String, Value>,
    manifest_before: Map<String, Value>,
    manifest: Map<String, Value>,
    /// Each edit of `.npmrc`: the keys whose lines go, and what comes in their place.
    npmrc: Vec<NpmrcEdit>,
    /// The settings in `.npmrc`, and those of them that this pnpm doesn't read.
    npmrc_names: Vec<&'static str>,
    unread: Vec<String>,
    /// Keys of settings that stay in `.npmrc` for what their values hold, by the file
    /// they would have gone to.
    private: Vec<(Private, Home, String)>,
    lines: Vec<String>,
}

impl SettingsMove {
    pub(crate) fn read(root: &Path, version: &str) -> Result<Self> {
        let path = root.join("package.json");
        let manifest: Value = nub_core::package_json::load(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let manifest = manifest.get("pnpm").and_then(Value::as_object);
        let manifest = manifest.cloned().unwrap_or_default();
        let yaml = read_workspace_yaml(root)?.unwrap_or_default();
        Ok(Self {
            target: format!("pnpm@{version}"),
            pnpm: Pnpm::of(version),
            yaml_before: yaml.clone(),
            yaml,
            manifest_before: manifest.clone(),
            manifest,
            npmrc: Vec::new(),
            npmrc_names: Vec::new(),
            unread: Vec::new(),
            private: Vec::new(),
            lines: Vec::new(),
        })
    }

    /// Set `name` in the file this pnpm reads it from. A value that is there stays unless
    /// `wins`. Returns that file, `None` when it is none or keeps its value.
    fn put(&mut self, name: &str, value: Value, wins: bool) -> Option<Home> {
        let home = self.pnpm.home(name, &value)?;
        let settings = match home {
            Home::Yaml => &mut self.yaml,
            Home::Manifest => &mut self.manifest,
            Home::Npmrc => return Some(home),
        };
        let merged = match (settings.get(name), &value) {
            // A denial that the winning value does not repeat has to outlast it.
            (Some(Value::Object(held)), Value::Object(new)) if name == "allowBuilds" => {
                let (mut first, second) = match wins {
                    true => (new.clone(), held),
                    false => (held.clone(), new),
                };
                fill_in(&mut first, second);
                Some(Value::Object(first))
            }
            (Some(_), _) if !wins => return None,
            _ => None,
        };
        settings.insert(name.into(), merged.unwrap_or(value));
        Some(home)
    }

    /// Bring every setting to where the new pnpm reads it.
    pub(crate) fn settle(&mut self, root: &Path, before: SettingsBefore) {
        self.npmrc_names = before.npmrc.iter().map(|it| it.name).collect();
        if before.files_read {
            self.settle_npmrc(before.npmrc, !before.yaml_wins);
        }
        if !self.pnpm.reads_manifest() {
            if before.files_read {
                self.settle_manifest();
            }
            self.fold_builds();
            self.settle_yaml(root, before.yaml_wins);
        } else {
            self.settle_yaml(root, before.yaml_wins);
            self.split_builds();
        }
        // An older one refuses the file without them.
        let listed = self.yaml.get("packages");
        let listed = listed
            .and_then(Value::as_array)
            .is_some_and(|it| !it.is_empty());
        if self.pnpm.0 < (10, 5, 0) && !self.yaml.is_empty() && !listed {
            self.yaml.insert("packages".into(), json!(["."]));
            let line = format!(
                "packages added, without which {} refuses the file",
                self.target
            );
            self.lines.push(format!("pnpm-workspace.yaml: {line}"));
        }
    }

    fn settle_npmrc(&mut self, npmrc: Vec<NpmrcSetting>, wins: bool) {
        let (mut moved, mut copied, mut split) = (Vec::new(), Vec::new(), Vec::new());
        for setting in npmrc {
            let NpmrcSetting {
                name,
                keys,
                value,
                one_line,
            } = setting;
            let key = keys.last().cloned().unwrap_or_default();
            let build_list = !self.pnpm.reads_manifest() && BUILD_LISTS.contains(&name);
            let leaves = match build_list {
                true => Some(Home::Yaml),
                false if self.pnpm.reads_npmrc(name, &value) => None,
                false => self.pnpm.home(name, &value).filter(|it| *it != Home::Npmrc),
            };
            let why = leaves.and_then(|home| Some((private(name, &value, home)?, home)));
            if let Some((why, home)) = why {
                self.private.push((why, home, key.clone()));
                if one_line {
                    self.npmrc.push((keys, npmrc_lines(name, &value)));
                    split.push(key);
                }
                continue;
            }
            if build_list {
                add_to_list(&mut self.yaml, name, value);
                self.npmrc.push((keys, Vec::new()));
                moved.push((Home::Yaml, key));
                continue;
            }
            let lines = one_line.then(|| npmrc_lines(name, &value));
            let stays = if self.pnpm.reads_npmrc(name, &value) {
                if !self.pnpm.has(name) {
                    self.unread.push(key.clone());
                }
                true
            } else {
                let held = self.yaml.contains_key(name) || self.manifest.contains_key(name);
                match self.put(name, value, wins) {
                    Some(Home::Npmrc) => {
                        self.unread.push(key.clone());
                        true
                    }
                    // Nub takes the layout from `.npmrc` alone, whatever the package manager.
                    Some(home) if is_layout(name) => {
                        copied.push((home, key.clone()));
                        true
                    }
                    Some(home) => {
                        moved.push((home, key.clone()));
                        false
                    }
                    None if held && is_layout(name) => true,
                    // The other file's value counts, as it did.
                    None => {
                        self.unread.push(key.clone());
                        true
                    }
                }
            };
            // A list on one line is a single entry to a pnpm, and to Nub under one.
            match (stays, lines) {
                (true, Some(lines)) => {
                    self.npmrc.push((keys, lines));
                    split.push(key);
                }
                (false, _) => self.npmrc.push((keys, Vec::new())),
                (true, None) => {}
            }
        }
        for home in [Home::Yaml, Home::Manifest] {
            let keys = |of: &[(Home, String)]| {
                let keys = of.iter().filter(|it| it.0 == home).map(|it| it.1.as_str());
                keys.collect::<Vec<_>>().join(", ")
            };
            let (moved, copied) = (keys(&moved), keys(&copied));
            if !moved.is_empty() {
                let line = format!(".npmrc: {moved} moved to {}", home.file());
                self.lines.push(line);
            }
            if !copied.is_empty() {
                self.lines.push(format!(
                    ".npmrc: {copied} copied to {} (Nub takes the layout from .npmrc)",
                    home.file()
                ));
            }
        }
        if !split.is_empty() {
            let keys = split.join(", ");
            let line = format!(".npmrc: {keys} written with a line for each entry");
            self.lines.push(line);
        }
    }

    /// pnpm 11 and later read no `pnpm` object in `package.json`. The value there counted.
    fn settle_manifest(&mut self) {
        let mut moved = Vec::new();
        for (name, value) in std::mem::take(&mut self.manifest) {
            if BUILD_LISTS.contains(&name.as_str()) {
                add_to_list(&mut self.yaml, &name, value);
                moved.push(format!("pnpm.{name}"));
                continue;
            }
            match self.put(&name, value.clone(), true) {
                Some(Home::Yaml | Home::Manifest) => moved.push(format!("pnpm.{name}")),
                // Nub doesn't read one that no pnpm has from here either.
                Some(Home::Npmrc) | None => {
                    self.manifest.insert(name, value);
                }
            }
        }
        if !moved.is_empty() {
            let moved = moved.join(", ");
            let line = format!("package.json: {moved} moved to pnpm-workspace.yaml");
            self.lines.push(line);
        }
    }

    /// Take out of the yaml what a pnpm before 10.6 reads elsewhere, and a setting that no
    /// pnpm has.
    fn settle_yaml(&mut self, root: &Path, yaml_wins: bool) {
        let (mut to_manifest, mut to_npmrc) = (Vec::new(), Vec::new());
        for (name, value) in self.yaml.clone() {
            if matches!(name.as_str(), "packages" | "catalog" | "catalogs") {
                continue;
            }
            if name == "registries" && self.pnpm.0 < (10, 6, 0) && yaml_wins {
                for line in aube_registry::config::workspace_yaml_registries(root) {
                    let key = line.0.clone();
                    self.npmrc.push((vec![key], vec![line]));
                }
                self.yaml.shift_remove(&name);
                to_npmrc.push(name);
                continue;
            }
            match self.pnpm.home(&name, &value) {
                Some(Home::Manifest) => {
                    if self
                        .put(&name, value, !self.manifest.contains_key(&name))
                        .is_some()
                    {
                        self.yaml.shift_remove(&name);
                        to_manifest.push(name);
                    }
                }
                // What Nub took from `.npmrc` for the layout stays.
                Some(Home::Npmrc)
                    if yaml_wins
                        && !(is_layout(&name) && self.npmrc_names.iter().any(|it| *it == name)) =>
                {
                    let lines = npmrc_lines(&name, &value);
                    let keys = lines
                        .iter()
                        .map(|(key, _)| aube_settings::npmrc_base_key(key));
                    let mut keys: Vec<String> = keys.map(str::to_string).collect();
                    keys.dedup();
                    if !self.pnpm.has(&name) {
                        self.unread.push(to_kebab_case(&name));
                    }
                    self.npmrc.push((keys, lines));
                    self.yaml.shift_remove(&name);
                    to_npmrc.push(name);
                }
                _ => {}
            }
        }
        for (names, home) in [(to_manifest, Home::Manifest), (to_npmrc, Home::Npmrc)] {
            if !names.is_empty() {
                let (names, file) = (names.join(", "), home.file());
                self.lines
                    .push(format!("pnpm-workspace.yaml: {names} moved to {file}"));
            }
        }
    }

    /// pnpm 11 has only `allowBuilds`.
    fn fold_builds(&mut self) {
        let found: Vec<&str> = (BUILD_LISTS.iter().copied())
            .filter(|list| self.yaml.get(*list).is_some_and(Value::is_array))
            .collect();
        if found.is_empty() {
            return;
        }
        let builds = fold_build_lists(&self.yaml);
        for list in &found {
            self.yaml.shift_remove(*list);
        }
        self.yaml
            .insert("allowBuilds".into(), Value::Object(builds));
        let found = found.join(", ");
        let line = format!("pnpm-workspace.yaml: {found} written as allowBuilds");
        self.lines.push(line);
    }

    /// pnpm before 10.26 has no `allowBuilds`, only a list of what may build and one of what
    /// is known not to. With `neverBuiltDependencies` it builds everything else, and pnpm 10
    /// stops over `allowBuilds` or an approval beside that list.
    fn split_builds(&mut self) {
        const ALL_BUT: &str = "neverBuiltDependencies";
        let homes = [(Home::Manifest, &self.manifest), (Home::Yaml, &self.yaml)];
        let all_but = homes.into_iter().find_map(|(home, settings)| {
            let list = settings.get(ALL_BUT).filter(|it| it.is_array())?;
            Some((home, list.clone()))
        });
        if self.pnpm.has("allowBuilds") && all_but.is_none() {
            return;
        }
        let mut builds = Map::new();
        for settings in [&mut self.manifest, &mut self.yaml] {
            if let Some(Value::Object(held)) = settings.shift_remove("allowBuilds") {
                fill_in(&mut builds, &held);
            }
        }
        if builds.is_empty() {
            return;
        }
        if let Some((_, list)) = &all_but {
            let list = (ALL_BUT.to_string(), list.clone());
            let map = ("allowBuilds".to_string(), Value::Object(builds));
            builds = fold_build_lists(&Map::from_iter([list, map]));
            builds.retain(|_, approved| *approved == false);
        }
        // An older one takes a name alone: without its version, more would be approved.
        let versions_taken = self.pnpm.0 >= (10, 19, 0) && all_but.is_none();
        let (names, versions): (Vec<_>, Vec<_>) = (builds.into_iter())
            .partition(|(package, _)| versions_taken || !package[1..].contains('@'));
        let list = |approved: bool| {
            let names = names
                .iter()
                .filter(|(_, it)| it.as_bool() == Some(approved));
            names.map(|(name, _)| json!(name)).collect::<Vec<_>>()
        };
        let (approved, denied) = (list(true), list(false));
        let unanswered: Vec<_> = (names.iter()).filter(|(_, it)| !it.is_boolean()).collect();
        // pnpm 9 builds everything without a list of approvals, so one is written even if
        // nothing goes on it. It doesn't know the list of denials and needs none beside the
        // other, but an install by Nub reads it, and so does a later switch.
        let approvals = all_but.is_none().then_some("onlyBuiltDependencies");
        let denials = match all_but {
            Some(_) => Some(ALL_BUT),
            None => (!denied.is_empty()).then_some("ignoredBuiltDependencies"),
        };
        // Both are among the settings of `package.json`, where pnpm 10.5 began to read the yaml.
        let home = match self.pnpm.home("onlyBuiltDependencies", &Value::Null) {
            Some(Home::Yaml) => Home::Yaml,
            _ => Home::Manifest,
        };
        let home = all_but.as_ref().map_or(home, |(home, _)| *home);
        let (mut written, mut is_empty) = (Vec::new(), false);
        for (name, packages) in [(approvals, approved), (denials, denied)] {
            let Some(name) = name else { continue };
            let settings = match home {
                Home::Yaml => &mut self.yaml,
                _ => &mut self.manifest,
            };
            if all_but.is_some() {
                // An approval took its package off the list.
                settings.insert(name.into(), json!([]));
            }
            add_to_list(settings, name, Value::Array(packages));
            is_empty |= approvals == Some(name) && settings[name] == json!([]);
            written.push(name);
        }
        let (file, written) = (home.file(), written.join(" and "));
        self.lines
            .push(format!("{file}: allowBuilds written as {written}"));
        if is_empty {
            let line = format!(
                "onlyBuiltDependencies is empty, so {} builds nothing",
                self.target
            );
            self.lines.push(format!("{file}: {line}"));
        }
        let quoted = |entries: Vec<&String>| {
            let entries = entries.into_iter().map(|it| format!("`{it}`"));
            entries.collect::<Vec<_>>().join(", ")
        };
        let versions = quoted(versions.iter().map(|(it, _)| it).collect());
        let unanswered = quoted(unanswered.iter().map(|(it, _)| it).collect());
        for (packages, why) in [
            (versions, format!("{} takes no version there", self.target)),
            (unanswered, "it's neither true nor false".into()),
        ] {
            if !packages.is_empty() {
                let line = format!("allowBuilds: left out {packages}, as {why}");
                self.lines.push(line);
            }
        }
    }

    /// Write the files. Returns the lines of the summary, none where nothing changed.
    pub(crate) fn write(mut self, root: &Path) -> Result<Vec<String>> {
        let mut lines = std::mem::take(&mut self.lines);
        lines.extend(self.write_yaml(root)?);
        self.write_manifest(root)?;
        lines.extend(self.write_npmrc(root)?);
        lines.extend(self.unread_lines());
        Ok(lines)
    }

    fn write_yaml(&self, root: &Path) -> Result<Option<String>> {
        let path = root.join("pnpm-workspace.yaml");
        let changed = changed_keys(&self.yaml_before, &self.yaml);
        let gone: Vec<&String> = (self.yaml_before.keys())
            .filter(|key| !self.yaml.contains_key(*key))
            .collect();
        if changed.is_empty() && gone.is_empty() {
            return Ok(None);
        }
        if self.yaml.is_empty() {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            return Ok(Some(
                "pnpm-workspace.yaml: removed (nothing left in it)".into(),
            ));
        }
        let settings = changed
            .iter()
            .map(|key| {
                let value = aube_manifest::to_yaml_value(&self.yaml[*key])?;
                Ok((serde_yaml::Value::from(*key), value))
            })
            .collect::<Result<serde_yaml::Mapping, serde_yaml::Error>>()
            .context("serializing pnpm-workspace.yaml")?;
        aube_manifest::workspace::edit_workspace_yaml(&path, |yaml| {
            for key in &gone {
                yaml.shift_remove(key.as_str());
            }
            yaml.extend(settings);
            Ok(())
        })
        .map_err(present::carry)?;
        Ok(None)
    }

    fn write_manifest(&self, root: &Path) -> Result<()> {
        if self.manifest == self.manifest_before {
            return Ok(());
        }
        nub_core::pm::resolve::edit_root_manifest(root, |manifest| {
            match self.manifest.is_empty() {
                true => manifest.shift_remove("pnpm"),
                false => manifest.insert("pnpm".into(), Value::Object(self.manifest.clone())),
            };
        })?;
        Ok(())
    }

    fn write_npmrc(&self, root: &Path) -> Result<Option<String>> {
        let path = root.join(".npmrc");
        for (keys, lines) in &self.npmrc {
            npmrc_replace(&path, keys, lines)?;
        }
        if self.npmrc.is_empty() || !read_npmrc(root)?.trim().is_empty() {
            return Ok(None);
        }
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        Ok(Some(".npmrc: removed (nothing left in it)".into()))
    }

    /// The settings that the new pnpm doesn't read where they are.
    fn unread_lines(&self) -> Vec<String> {
        let unread = |settings: &Map<String, Value>, file: Home| {
            let read = |name: &str, value: &Value| match (name, file) {
                ("packages" | "catalog" | "catalogs", Home::Yaml) => true,
                // pnpm 10 takes these from both.
                (name, Home::Manifest) if self.pnpm.reads_manifest() => {
                    self.pnpm.has(name) && PNPM_MANIFEST_SETTINGS.contains(&name)
                }
                (name, file) => self.pnpm.has(name) && self.pnpm.home(name, value) == Some(file),
            };
            let names = settings.iter().filter(|(name, value)| !read(name, value));
            names.map(|(name, _)| name.clone()).collect::<Vec<_>>()
        };
        // pnpm 12 stops on a setting it doesn't know in the yaml of a project that pins
        // it, as this switch does, where an earlier pnpm warns.
        let refuses = |name: &String| self.pnpm.0 >= REFUSES_UNKNOWN && not_in_pnpm(name);
        let refused: Vec<&String> = self.yaml.keys().filter(|it| refuses(it)).collect();
        let yaml = unread(&self.yaml, Home::Yaml);
        let yaml: Vec<String> = yaml.into_iter().filter(|it| !refuses(it)).collect();
        let manifest = unread(&self.manifest, Home::Manifest);
        let found = [
            (Home::Yaml, yaml),
            (Home::Manifest, manifest),
            (Home::Npmrc, self.unread.clone()),
        ];
        let found = found.into_iter().filter(|(_, names)| !names.is_empty());
        let mut lines: Vec<String> = found
            .map(|(file, names)| unread_line(file, &self.target, &names))
            .collect();
        if !refused.is_empty() {
            let names: Vec<&str> = refused.iter().map(|it| it.as_str()).collect();
            let (target, names) = (&self.target, names.join(", "));
            lines.push(format!(
                "pnpm-workspace.yaml: kept, though {target} refuses {names} once the project \
                 pins it"
            ));
        }
        for why in [Private::Login, Private::Variable] {
            for home in [Home::Yaml, Home::Manifest] {
                let keys: Vec<String> = (self.private.iter())
                    .filter(|it| it.0 == why && it.1 == home)
                    .map(|it| it.2.clone())
                    .collect();
                if keys.is_empty() {
                    continue;
                }
                let (target, keys, file) = (&self.target, keys.join(", "), home.file());
                lines.push(match why {
                    Private::Login => format!(
                        ".npmrc: kept, though {target} doesn't read {keys}: an address with a \
                         login doesn't go into {file}"
                    ),
                    Private::Variable => format!(
                        ".npmrc: kept, though {target} doesn't read {keys}: {file} would leave \
                         the variables unexpanded"
                    ),
                });
            }
        }
        lines
    }
}

/// Add the entries of the list `value` that `settings` doesn't have under `name` yet.
fn add_to_list(settings: &mut Map<String, Value>, name: &str, value: Value) {
    let items = match value {
        Value::Array(items) => items,
        item => vec![item],
    };
    let held = settings.entry(name).or_insert_with(|| json!([]));
    if let Value::Array(held) = held {
        for item in items {
            if !held.contains(&item) {
                held.push(item);
            }
        }
    }
}

fn unread_line(file: Home, target: &str, names: &[String]) -> String {
    let names = names.join(", ");
    format!(
        "{}: kept, though {target} doesn't read {names}",
        file.file()
    )
}

/// The settings that are new in `after` or have another value.
fn changed_keys<'a>(before: &Map<String, Value>, after: &'a Map<String, Value>) -> Vec<&'a str> {
    let changed = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(value));
    changed.map(|(key, _)| key.as_str()).collect()
}

/// The summary line for the settings in the project's `.npmrc` that `name@version`, npm,
/// Yarn or Bun, doesn't read.
pub(crate) fn unread_npmrc_line(root: &Path, name: &str, version: &str) -> Result<Option<String>> {
    let reads = match name {
        "npm" => NPM_READS,
        "bun" => BUN_READS,
        _ if nub_core::pm::resolve::yarn_range_major(version) == Some(1) => YARN_READS,
        // Yarn 2 and later read no `.npmrc`.
        _ => &[],
    };
    let settings = npmrc_settings(&read_npmrc(root)?);
    // Nub reads one that no pnpm has under every package manager.
    let unread = settings
        .into_iter()
        .filter(|it| !reads.contains(&it.name) && !not_in_pnpm(it.name));
    let keys: Vec<String> = unread.filter_map(|it| it.keys.last().cloned()).collect();
    let target = format!("{name}@{version}");
    Ok((!keys.is_empty()).then(|| unread_line(Home::Npmrc, &target, &keys)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// A project with `files`, switched from a package manager by whose rules `npmrc_wins`
    /// and `files_read`, to `pnpm@<version>`. Returns the summary.
    fn switch(
        dir: &Path,
        files: &[(&str, &str)],
        before: (bool, bool),
        version: &str,
    ) -> Vec<String> {
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let npmrc = std::fs::read_to_string(dir.join(".npmrc")).unwrap_or_default();
        let before = SettingsBefore {
            npmrc: npmrc_settings(&npmrc),
            yaml_wins: !before.0,
            files_read: before.1,
            resolutions_read: true,
            is_pnpms: false,
        };
        let mut moved = SettingsMove::read(dir, version).unwrap();
        moved.settle(dir, before);
        moved.write(dir).unwrap()
    }

    /// The engine context of a project that Nub reads `.npmrc` lists in as a pnpm does or not.
    fn context(lists_verbatim: bool) -> crate::pm_engine::EngineGuard {
        let guard = crate::pm_engine::EngineGuard::take();
        aube_util::update_engine_context(|c| c.npmrc_lists_verbatim = lists_verbatim);
        guard
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    fn yaml(dir: &Path) -> Value {
        serde_yaml::from_str(&read(dir, "pnpm-workspace.yaml")).unwrap()
    }

    #[test]
    fn each_pnpm_reads_a_setting_where_it_looks() {
        let (scalar, map) = (json!(true), json!({}));
        for (version, name, value, npmrc, home) in [
            (
                "9.15.9",
                "strictPeerDependencies",
                &scalar,
                true,
                Some(Home::Npmrc),
            ),
            (
                "9.15.9",
                "packageExtensions",
                &map,
                false,
                Some(Home::Manifest),
            ),
            ("10.5.0", "overrides", &map, false, Some(Home::Manifest)),
            ("10.5.0", "packageExtensions", &map, false, Some(Home::Yaml)),
            (
                "10.5.0",
                "strictPeerDependencies",
                &scalar,
                true,
                Some(Home::Npmrc),
            ),
            (
                "10.34.9",
                "strictPeerDependencies",
                &scalar,
                true,
                Some(Home::Yaml),
            ),
            ("10.34.9", "httpProxy", &scalar, false, Some(Home::Yaml)),
            (
                "10.7.1",
                "sharedWorkspaceLockfile",
                &scalar,
                true,
                Some(Home::Npmrc),
            ),
            ("10.34.9", "lockfile", &scalar, true, Some(Home::Npmrc)),
            (
                "11.29.1",
                "strictPeerDependencies",
                &scalar,
                false,
                Some(Home::Yaml),
            ),
            ("11.29.1", "httpProxy", &scalar, true, Some(Home::Yaml)),
            ("11.29.1", "globalBinDir", &scalar, false, None),
            ("12.30.1", "umask", &scalar, false, None),
        ] {
            let pnpm = Pnpm::of(version);
            assert_eq!(pnpm.reads_npmrc(name, value), npmrc, "{version} {name}");
            assert_eq!(pnpm.home(name, value), home, "{version} {name}");
        }
        assert!(!Pnpm::of("10.15.0").has("minimumReleaseAge"));
        assert!(Pnpm::of("10.16.0").has("minimumReleaseAge"));
        assert!(!Pnpm::of("12.0.0").has("npmPath"));
    }

    #[test]
    fn settings_from_nub_go_where_pnpm_11_reads_them() {
        let _context = context(false);
        let dir = tempfile::tempdir().unwrap();
        let npmrc = "registry=https://registry.example.com/\nstrict-peer-dependencies=true\n\
                     minimum-release-age=1440\npublic-hoist-pattern=[\"a\",\"b\"]\n\
                     global-bin-dir=/tmp/bin\nupdate-config.ignore-dependencies=[\"acme\"]\n\
                     shared-workspace-lockfile=false\ndefault-trust=false\njail-builds=true\n";
        let files = [("package.json", "{}"), (".npmrc", npmrc)];
        let lines = switch(dir.path(), &files, (true, true), "11.29.1");

        assert_eq!(
            yaml(dir.path()),
            json!({
                "strictPeerDependencies": true,
                "minimumReleaseAge": 1440,
                "publicHoistPattern": ["a", "b"],
                "updateConfig": { "ignoreDependencies": ["acme"] },
                "sharedWorkspaceLockfile": false,
            }),
            "{lines:?}"
        );
        // Nub reads the layout here, and a list on one line as one entry under pnpm.
        assert_eq!(
            read(dir.path(), ".npmrc"),
            "registry=https://registry.example.com/\npublic-hoist-pattern[]=a\n\
             public-hoist-pattern[]=b\nglobal-bin-dir=/tmp/bin\ndefault-trust=false\n\
             jail-builds=true\n"
        );
        let unread = ".npmrc: kept, though pnpm@11.29.1 doesn't read global-bin-dir";
        assert!(lines.iter().any(|it| it == unread), "{lines:?}");
        // No pnpm has these, and Nub reads them from `.npmrc` under any.
        let named = |it: &String| it.contains("default-trust") || it.contains("jail-builds");
        assert!(!lines.iter().any(named), "{lines:?}");
    }

    /// pnpm 12 stops on a setting it doesn't know in the yaml of a project that pins it, as
    /// the switch does. One that no pnpm has goes to `.npmrc`, and a map, which has no form
    /// there, is named.
    #[test]
    fn a_switch_to_pnpm_12_takes_settings_no_pnpm_has_out_of_the_yaml() {
        let _context = context(false);
        let dir = tempfile::tempdir().unwrap();
        let workspace = "packages:\n  - .\nstrictPeerDependencies: true\njailBuilds: true\n\
                         jailBuildPermissions:\n  sharp:\n    network: true\n";
        let files = [
            ("package.json", "{}"),
            ("pnpm-workspace.yaml", workspace),
            (".npmrc", "jail-builds=false\n"),
        ];
        let lines = switch(dir.path(), &files, (false, true), "12.30.1");

        let permissions = json!({ "sharp": { "network": true } });
        assert_eq!(
            yaml(dir.path()),
            json!({
                "packages": ["."],
                "strictPeerDependencies": true,
                "jailBuildPermissions": permissions,
            }),
            "{lines:?}"
        );
        // The yaml's value counted, and still does.
        assert_eq!(read(dir.path(), ".npmrc"), "jail-builds=true\n");
        let moved = "pnpm-workspace.yaml: jailBuilds moved to .npmrc";
        let refused = "pnpm-workspace.yaml: kept, though pnpm@12.30.1 refuses \
                       jailBuildPermissions once the project pins it";
        for line in [moved, refused] {
            assert!(lines.iter().any(|it| it == line), "{lines:?}");
        }
    }

    /// pnpm 11's list of what counts in `.npmrc` is for pnpm's settings, so one that no
    /// pnpm has must be marked to be read there, and must have a file that a pnpm 11
    /// project can set it in. pnpm's names are pnpm 12's, recorded from its source by
    /// `tests/reference-answers/record.mjs`, and the ones earlier releases had.
    #[test]
    fn a_setting_no_pnpm_has_is_marked_and_can_be_set_under_pnpm_11() {
        let recorded = recorded("settings");
        let earlier = SINCE.iter().chain(UNTIL).map(|(name, _)| *name);
        let pnpm: BTreeSet<&str> = (recorded.iter().map(String::as_str))
            .chain(earlier)
            .chain(MACHINE_SETTINGS.iter().copied())
            .collect();
        let npmrc = |setting: &meta::SettingMeta, read: fn(&str) -> bool| {
            setting.npmrc_keys.iter().any(|key| read(key))
        };
        for setting in meta::all_unfiltered() {
            let top = setting.name.split('.').next().unwrap_or_default();
            let has = pnpm.contains(top)
                || npmrc(setting, aube_registry::config::is_pnpm11_npmrc_readable_key);
            assert_eq!(
                setting.not_in_pnpm, !has,
                "{}: `notInPnpm` in settings.toml should say {}",
                setting.name, !has
            );
            let counts = |key: &str| aube_registry::config::is_read_from_pnpm11_npmrc(key, false);
            let settable = npmrc(setting, counts) || !setting.workspace_yaml_keys.is_empty();
            assert!(
                !setting.not_in_pnpm || !meta::is_supported(setting.name) || settable,
                "{} has no file that a pnpm 11 project can set it in",
                setting.name
            );
        }
    }

    /// The names under `field` that `tests/reference-answers/record.mjs` had from pnpm.
    fn recorded(field: &str) -> BTreeSet<String> {
        let answers = include_str!("../../../../tests/reference-answers/settings.json");
        let answers: Value = serde_json::from_str(answers).unwrap();
        serde_json::from_value(answers[field].clone()).unwrap()
    }

    /// Where `config set --global` says to hand a setting to pnpm, pnpm takes it, and
    /// where it doesn't, pnpm wouldn't. A map isn't asked about: `config set` takes none.
    #[test]
    fn a_setting_is_pnpms_to_set_globally_where_pnpm_takes_it() {
        let (settings, refused) = (recorded("settings"), recorded("notGlobal"));
        let in_yaml = |it: &&meta::SettingMeta| {
            it.workspace_yaml_keys.contains(&it.name) && it.type_ != "object"
        };
        let asked = meta::all_unfiltered().iter().filter(in_yaml);
        for setting in asked.filter(|it| settings.contains(it.name) && !it.layout) {
            assert_eq!(
                settable_globally(setting),
                !refused.contains(setting.name),
                "{}: `PROJECT_ONLY` differs from pnpm",
                setting.name
            );
        }
    }

    #[test]
    fn settings_from_nub_go_where_pnpm_9_reads_them() {
        let _context = context(false);
        let dir = tempfile::tempdir().unwrap();
        let workspace = "catalog:\n  ms: 2.1.2\noverrides:\n  ms: 2.1.2\nallowBuilds:\n  esbuild: true\n  \
                    core-js: false\n  sharp@0.33.0: true\n";
        let npmrc = "package-extensions={\"a@1\":{\"dependencies\":{\"b\":\"1\"}}}\n\
                     public-hoist-pattern=[\"a\",\"b\"]\nstrict-dep-builds=true\n";
        let files = [
            ("package.json", r#"{"name":"app"}"#),
            ("pnpm-workspace.yaml", workspace),
            (".npmrc", npmrc),
        ];
        let lines = switch(dir.path(), &files, (true, true), "9.15.9");

        let manifest: Value = serde_json::from_str(&read(dir.path(), "package.json")).unwrap();
        assert_eq!(
            manifest["pnpm"],
            json!({
                "packageExtensions": { "a@1": { "dependencies": { "b": "1" } } },
                "overrides": { "ms": "2.1.2" },
                "onlyBuiltDependencies": ["esbuild"],
                "ignoredBuiltDependencies": ["core-js"],
            }),
            "{lines:?}"
        );
        // pnpm 9 refuses a yaml that lists no project.
        let want = json!({ "catalog": { "ms": "2.1.2" }, "packages": ["."] });
        assert_eq!(yaml(dir.path()), want, "{lines:?}");
        assert_eq!(
            read(dir.path(), ".npmrc"),
            "public-hoist-pattern[]=a\npublic-hoist-pattern[]=b\nstrict-dep-builds=true\n"
        );
        for line in [
            "allowBuilds: left out `sharp@0.33.0`, as pnpm@9.15.9 takes no version there",
            "package.json#pnpm: kept, though pnpm@9.15.9 doesn't read ignoredBuiltDependencies",
            ".npmrc: kept, though pnpm@9.15.9 doesn't read strict-dep-builds",
        ] {
            assert!(lines.iter().any(|it| it == line), "{line}: {lines:?}");
        }
    }

    /// pnpm 9 builds everything without `onlyBuiltDependencies`, and refuses it beside
    /// `neverBuiltDependencies`.
    #[test]
    fn an_older_pnpm_builds_no_more_than_was_approved() {
        let _context = context(false);
        let (none, version) = (json!([]), "takes no version there");
        for (pnpm, builds, now, left_out) in [
            (
                "9.15.9",
                json!({ "sharp@0.33.0": true }),
                json!({ "onlyBuiltDependencies": none }),
                Some(("`sharp@0.33.0`", version)),
            ),
            (
                "9.15.9",
                json!({ "sharp@0.33.0": true, "core-js": false }),
                json!({
                    "onlyBuiltDependencies": none, "ignoredBuiltDependencies": ["core-js"],
                }),
                Some(("`sharp@0.33.0`", version)),
            ),
            (
                "9.15.9",
                json!({ "core-js@3.0.0": false }),
                json!({ "onlyBuiltDependencies": none }),
                Some(("`core-js@3.0.0`", version)),
            ),
            (
                "9.15.9",
                json!({ "esbuild": "set this to true or false" }),
                json!({ "onlyBuiltDependencies": none }),
                Some(("`esbuild`", "neither true nor false")),
            ),
            (
                "9.15.9",
                json!({ "core-js": false }),
                json!({
                    "onlyBuiltDependencies": none, "ignoredBuiltDependencies": ["core-js"],
                }),
                None,
            ),
            (
                "10.4.1",
                json!({ "sharp@0.33.0": true }),
                json!({ "onlyBuiltDependencies": none }),
                Some(("`sharp@0.33.0`", version)),
            ),
            (
                "10.4.1",
                json!({ "sharp@0.33.0": true, "core-js": false }),
                json!({
                    "onlyBuiltDependencies": none, "ignoredBuiltDependencies": ["core-js"],
                }),
                Some(("`sharp@0.33.0`", version)),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let files = [
                ("package.json", "{}"),
                (
                    "pnpm-workspace.yaml",
                    &*json!({ "allowBuilds": builds }).to_string(),
                ),
            ];
            let lines = switch(dir.path(), &files, (false, true), pnpm);

            let case = format!("{pnpm}, {builds}: {lines:?}");
            let manifest: Value = serde_json::from_str(&read(dir.path(), "package.json")).unwrap();
            assert_eq!(manifest, json!({ "pnpm": now }), "{case}");
            let says = |text: &str| lines.iter().any(|it| it.contains(text));
            let empty = format!("onlyBuiltDependencies is empty, so pnpm@{pnpm} builds nothing");
            assert!(says(&empty), "{case}");
            assert_eq!(says("left out"), left_out.is_some(), "{case}");
            if let Some((entry, why)) = left_out {
                assert!(
                    says(&format!("allowBuilds: left out {entry}, as ")),
                    "{case}"
                );
                assert!(says(why), "{case}");
            }
        }
    }

    /// pnpm 10 builds everything that isn't on `neverBuiltDependencies`, and stops if it finds
    /// `allowBuilds` or another list beside it.
    #[test]
    fn a_denial_joins_the_list_of_all_that_pnpm_10_may_not_build() {
        let _context = context(false);
        let builds = json!({ "bcrypt": true, "sharp": false, "ms@2.1.3": false, "core-js": true });
        let listed = json!({ "neverBuiltDependencies": ["esbuild", "bcrypt"] });
        let now = json!({ "neverBuiltDependencies": ["esbuild", "sharp"] });
        for (version, in_yaml) in [
            ("9.15.9", false),
            ("10.20.0", false),
            ("10.34.10", false),
            ("10.34.10", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut yaml_before = json!({ "allowBuilds": builds });
            let mut manifest_before = json!({});
            match in_yaml {
                true => (yaml_before.as_object_mut().unwrap())
                    .extend(listed.as_object().unwrap().clone()),
                false => manifest_before = json!({ "pnpm": listed }),
            }
            let files = [
                ("package.json", &*manifest_before.to_string()),
                ("pnpm-workspace.yaml", &*yaml_before.to_string()),
            ];
            let lines = switch(dir.path(), &files, (false, true), version);

            let case = format!("{version}, {in_yaml}: {lines:?}");
            let manifest: Value = serde_json::from_str(&read(dir.path(), "package.json")).unwrap();
            match in_yaml {
                true => assert_eq!(
                    (manifest, yaml(dir.path())),
                    (json!({}), now.clone()),
                    "{case}"
                ),
                false => {
                    assert_eq!(manifest, json!({ "pnpm": now }), "{case}");
                    assert_eq!(read(dir.path(), "pnpm-workspace.yaml"), "", "{case}");
                }
            }
            let left_out = lines
                .iter()
                .filter(|it| it.contains("left out `ms@2.1.3`,"));
            assert_eq!(left_out.count(), 1, "{case}");
        }
    }

    #[test]
    fn a_switch_from_pnpm_10_to_11_moves_what_10_read() {
        let _context = context(true);
        let dir = tempfile::tempdir().unwrap();
        let manifest =
            r#"{"pnpm":{"overrides":{"ms":"2.1.2"},"onlyBuiltDependencies":["esbuild"]}}"#;
        let files = [
            ("package.json", manifest),
            (
                "pnpm-workspace.yaml",
                "packages: [a]\nminimumReleaseAge: 1440\n",
            ),
            (
                ".npmrc",
                "minimum-release-age=5\nauto-install-peers=false\nonly-built-dependencies[]=sharp\n",
            ),
        ];
        let lines = switch(dir.path(), &files, (false, true), "11.29.1");

        assert_eq!(
            yaml(dir.path()),
            json!({
                "packages": ["a"],
                "minimumReleaseAge": 1440,
                "autoInstallPeers": false,
                "overrides": { "ms": "2.1.2" },
                "allowBuilds": { "sharp": true, "esbuild": true },
            }),
            "{lines:?}"
        );
        let manifest: Value = serde_json::from_str(&read(dir.path(), "package.json")).unwrap();
        assert_eq!(manifest, json!({}));
        // The yaml's value counted.
        assert_eq!(read(dir.path(), ".npmrc"), "minimum-release-age=5\n");
        let unread = ".npmrc: kept, though pnpm@11.29.1 doesn't read minimum-release-age";
        assert!(lines.iter().any(|it| it == unread), "{lines:?}");
    }

    #[test]
    fn a_switch_under_the_same_rules_changes_nothing() {
        let _context = context(true);
        for (version, before) in [("12.30.1", (false, false)), ("10.34.9", (false, true))] {
            let dir = tempfile::tempdir().unwrap();
            let files = [
                ("package.json", r#"{"name":"app"}"#),
                (
                    "pnpm-workspace.yaml",
                    "minimumReleaseAge: 1440\nallowBuilds:\n  esbuild: true\n",
                ),
                (
                    ".npmrc",
                    "node-linker=hoisted\nstrict-peer-dependencies=true\n",
                ),
            ];
            let lines = switch(dir.path(), &files, before, version);
            assert_eq!(lines, Vec::<String>::new(), "{version}");
            for (name, text) in files {
                assert_eq!(read(dir.path(), name), text, "{version} {name}");
            }
        }
    }

    /// Yarn's `parent/child` and `**` are errors to pnpm, and pnpm 11 has no `resolutions`.
    #[test]
    fn resolutions_go_where_the_new_pnpm_reads_them() {
        let yarns = json!({ "a/b": "npm:1.0.0", "**/b@npm:^2.0.0": "2.0.0", "a/**/c": "3.0.0",
            "a/b/c": "4.0.0", "b": "5.0.0" });
        let pnpms = json!({ "a>b": "1.0.0", "b@^2.0.0": "2.0.0", "a>c": "3.0.0", "b": "5.0.0" });
        let held = json!({ "b": "9.0.0" });
        let mut joined = pnpms.clone();
        joined["b"] = held["b"].clone();
        for (version, counted, is_pnpms, resolutions, overrides, pnpm) in [
            ("10.34.4", true, false, Some(&pnpms), &held, &held),
            ("11.29.1", true, false, None, &joined, &held),
            ("11.29.1", true, true, None, &held, &joined),
            ("11.29.1", false, false, Some(&yarns), &held, &held),
        ] {
            let manifest =
                json!({ "resolutions": yarns, "overrides": held, "pnpm": { "overrides": held } });
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("package.json"), manifest.to_string()).unwrap();
            let before = SettingsBefore {
                npmrc: Vec::new(),
                yaml_wins: true,
                files_read: true,
                resolutions_read: counted,
                is_pnpms,
            };
            let said = before.settle_resolutions(dir.path(), version).unwrap();
            let mut want = json!({ "overrides": overrides, "pnpm": { "overrides": pnpm } });
            if let Some(resolutions) = resolutions {
                want["resolutions"] = resolutions.clone();
            }
            let written: Value = serde_json::from_str(&read(dir.path(), "package.json")).unwrap();
            assert_eq!(written, want, "{version} {is_pnpms}");
            let said = said.join("\n");
            for note in ["applies `a>c` to", "removed `a/b/c: 4.0.0`"] {
                assert_eq!(said.contains(note), counted, "{version}: {said}");
            }
        }
    }

    /// `.npmrc` is often kept out of the repository and the yaml never is, so a login in an
    /// address stays where it is, and so does a variable the yaml would leave as it is.
    #[test]
    fn a_login_or_an_unexpanded_variable_stays_in_npmrc() {
        let _context = context(false);
        let dir = tempfile::tempdir().unwrap();
        let npmrc = "noproxy=${ACME_HOSTS}\nstore-dir=${ACME_DIR}/store\n\
                     public-hoist-pattern[]=${ACME_PATTERN}\n\
                     node-download-mirrors={\"node\":\"https://octocat:hunter2@mirror.example.com/\"}\n";
        let files = [("package.json", "{}"), (".npmrc", npmrc)];
        let lines = switch(dir.path(), &files, (true, true), "11.29.1");
        // pnpm fills in a plain string setting of the yaml.
        assert_eq!(yaml(dir.path()), json!({ "storeDir": "${ACME_DIR}/store" }));
        assert_eq!(
            read(dir.path(), ".npmrc"),
            npmrc.replace("store-dir=${ACME_DIR}/store\n", "")
        );
        let (login, variables) = (
            ": an address with a login doesn't go into pnpm-workspace.yaml",
            ": pnpm-workspace.yaml would leave the variables unexpanded",
        );
        let target = ".npmrc: kept, though pnpm@11.29.1 doesn't read";
        for want in [
            format!("{target} node-download-mirrors{login}"),
            format!("{target} noproxy, public-hoist-pattern{variables}"),
        ] {
            assert!(lines.contains(&want), "{want}: {lines:?}");
        }
        assert!(!lines.iter().any(|it| it.contains("hunter2")), "{lines:?}");

        for (proxy, moved) in [
            ("http://octocat:hunter2@proxy.example.com:8080/", false),
            ("http://proxy.example.com:8080/", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let npmrc = format!("http-proxy={proxy}\n");
            let files = [("package.json", "{}"), (".npmrc", npmrc.as_str())];
            switch(dir.path(), &files, (true, true), "10.34.9");
            assert_eq!(
                dir.path().join("pnpm-workspace.yaml").exists(),
                moved,
                "{proxy}"
            );
            assert_eq!(read(dir.path(), ".npmrc").is_empty(), moved, "{proxy}");
        }
    }

    #[test]
    fn npm_yarn_and_bun_name_the_settings_they_dont_read() {
        let _context = context(false);
        let dir = tempfile::tempdir().unwrap();
        let npmrc = "registry=https://registry.example.com/\nsave-exact=true\n\
                     node-linker=hoisted\nstrict-peer-dependencies=true\n";
        std::fs::write(dir.path().join(".npmrc"), npmrc).unwrap();
        for (name, version, unread) in [
            ("npm", "11.6.0", "node-linker, strict-peer-dependencies"),
            ("bun", "1.3.14", "strict-peer-dependencies"),
            (
                "yarn",
                "4.9.2",
                "save-exact, node-linker, strict-peer-dependencies",
            ),
        ] {
            let line = unread_npmrc_line(dir.path(), name, version).unwrap();
            let want = format!(".npmrc: kept, though {name}@{version} doesn't read {unread}");
            assert_eq!(line, Some(want));
        }
    }
}
