//! Resolve typed setting values using the [`meta`](super::meta)
//! registry as the single source of truth for *which* keys map to
//! which setting.
//!
//! The registry (generated at build time from `settings.toml`)
//! records, for every setting:
//!
//!   - its canonical pnpm name
//!   - the `sources.npmrc` keys that populate it from `.npmrc`
//!   - the `sources.workspaceYaml` keys that populate it from
//!     `pnpm-workspace.yaml` / `aube-workspace.yaml`
//!   - the `sources.env` variables that populate it from the shell
//!   - the `sources.cli` flags that populate it from clap
//!   - the type of the value
//!
//! This module is the *value* side of the same registry: given a
//! setting name and a bag of raw source inputs, it walks the metadata
//! and returns the resolved value. Adding a new setting is then a
//! one-place change in `settings.toml` — no corresponding edit in the
//! `NpmConfig::apply` parser or anywhere else.
//!
//! Supported scalar types are `bool`, `string` (including `path` and
//! quoted-union enum strings), `int` (as `u64`), and `list<string>`.
//! Supported sources are `.npmrc` entries, aube's user config file, a
//! raw `pnpm-workspace.yaml` map, captured environment variables, and
//! parsed CLI flags.

use std::sync::{OnceLock, PoisonError, RwLock};

use crate::meta;

/// Process-wide CLI overrides: generic `--config.<key>` flags, and the flags
/// that several commands spell a setting with. Walked by every `*_from_cli`
/// helper *after* the per-callsite `cli` slice, so command-specific flags keep
/// first-match priority and these act as a fallback that still wins over env /
/// file sources.
static GLOBAL_CLI_OVERRIDES: RwLock<Vec<(&'static str, &'static str)>> = RwLock::new(Vec::new());

/// Add settings that the command line names. A later one wins over an earlier
/// one of the same setting. They stay for the life of the process.
pub fn add_global_cli_overrides(overrides: impl IntoIterator<Item = (String, String)>) {
    let overrides = overrides.into_iter();
    let overrides = overrides.map(|(key, value)| (&*key.leak(), &*value.leak()));
    let all = GLOBAL_CLI_OVERRIDES.write();
    all.unwrap_or_else(PoisonError::into_inner)
        .extend(overrides);
}

/// Bundle of source inputs consumed by the per-setting typed
/// accessors in [`resolved`]. Each field is a borrowed view so
/// callers can reuse the same owned values across many lookups
/// without cloning.
///
/// File-source fields are split by scope (user vs project) so the
/// resolver can apply the locality principle — project-scope entries
/// outrank user-scope entries, and within a scope aube's own config
/// outranks `.npmrc`. See the module-level docs for the full chain.
#[derive(Clone, Copy)]
pub struct ResolveCtx<'a> {
    /// Managed hardening config (`/etc/aube/managed.toml` plus any
    /// additive test/deployment override). This source is not part of
    /// normal precedence: generated accessors resolve the ordinary
    /// effective value first, then this managed source can only keep
    /// or strengthen it for settings with an explicit managed policy.
    pub managed_aube_config: &'a [(String, String)],
    /// Project-scope aube config (`<cwd>/.config/aube/config.toml`).
    /// Highest-precedence file source by default — a project may pin
    /// settings here as an alternative to committing them into the
    /// project `.npmrc` shared with npm/pnpm/yarn.
    pub project_aube_config: &'a [(String, String)],
    /// Project-scope `.npmrc` (`<cwd>/.npmrc`) plus any
    /// `npmrcAuthFile` it points at, in load order.
    pub project_npmrc: &'a [(String, String)],
    /// Project configuration supplied by an embedding host. This is a distinct
    /// tier below CLI/environment and above the ordinary file/global sources.
    /// Standalone aube leaves it empty.
    pub project_config: &'a [(String, String)],
    /// User-scope aube config (`~/.config/aube/config.toml`). Aube's
    /// authoritative store for user-level settings written via
    /// `aube config set` — outranks `~/.npmrc` so leftover entries in
    /// a shared `.npmrc` don't silently shadow what aube wrote.
    pub user_aube_config: &'a [(String, String)],
    /// User-scope `.npmrc` (`~/.npmrc` or `NPM_CONFIG_USERCONFIG`) plus
    /// pnpm's global `auth.ini`, in load order.
    pub user_npmrc: &'a [(String, String)],
    /// Raw top-level map from `pnpm-workspace.yaml` /
    /// `aube-workspace.yaml`, as returned by
    /// `aube_manifest::workspace::load_raw`.
    pub workspace_yaml: &'a std::collections::BTreeMap<String, yaml_serde::Value>,
    /// Raw top-level map from pnpm's *global* `config.yaml`
    /// (`<configDir>/config.yaml`, pnpm v11), parsed with the same YAML
    /// reader pnpm uses for the workspace manifest and consulted through
    /// the same `*_from_workspace_yaml` helpers (camelCase keys). It is a
    /// GLOBAL / user-scope source: by the default precedence it ranks
    /// below the project-root `workspace_yaml` (a project
    /// `pnpm-workspace.yaml` overrides the user's global `config.yaml`,
    /// matching pnpm v11) and above the user `.npmrc` / aube config.
    /// Populated under the separate `read_pnpm_global_config` posture —
    /// on-by-default for standalone aube (which is a pnpm-compatible PM).
    /// Embedders may derive that posture from project identity; Nub enables it
    /// only for a provable pnpm-v11+ incumbent. [`empty_yaml_map`] is used
    /// otherwise.
    pub global_config_yaml: &'a std::collections::BTreeMap<String, yaml_serde::Value>,
    /// Captured environment variables relevant to settings. In
    /// production this is populated by [`capture_env`]; tests build a
    /// literal slice. `sources.env` alias order defines priority; within
    /// one alias, lookups iterate from the end so later entries win.
    pub env: &'a [(String, String)],
    /// Parsed CLI flag values for the command being executed. Each
    /// entry is a `(flag_name, value)` pair where `flag_name` matches
    /// a `sources.cli` alias declared in `settings.toml`. Values
    /// should already be normalized to the raw form the type-specific
    /// parser expects (`"true"`/`"false"` for bools, etc).
    pub cli: &'a [(String, String)],
    /// Lowest-priority defaults supplied by an embedder. An embedding host
    /// (a tool that drives aube's command layer as a library) feeds setting
    /// defaults here through the normal settings path; every user- and
    /// project-level source overrides them. Standalone aube leaves this
    /// empty, so the per-setting built-in defaults from `settings.toml`
    /// apply unchanged. Keyed by the same canonical setting names as the
    /// file sources.
    pub embedder_defaults: &'a [(String, String)],
}

impl<'a> ResolveCtx<'a> {
    /// Construct a context that only sees the merged-`.npmrc` and
    /// workspace-yaml file sources. Convenience for tests and call
    /// sites that don't need scope splitting or env/cli plumbing.
    ///
    /// The supplied `.npmrc` slice is treated as project-scope so its
    /// values win over the (empty) user-scope sources — matching
    /// the install-time precedence callers used to rely on before the
    /// split.
    pub fn files_only(
        npmrc: &'a [(String, String)],
        workspace_yaml: &'a std::collections::BTreeMap<String, yaml_serde::Value>,
    ) -> Self {
        Self {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml,
            // No global config.yaml on the reduced files-only path — these
            // callers (lockfile/workspace readers) resolve project-shaped
            // settings, not the user's global pnpm config.
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            // Process-global embedder defaults still apply on this reduced
            // path so embedder-fed setting defaults reach lockfile/workspace
            // readers that build a `files_only` ctx.
            embedder_defaults: embedder_defaults(),
        }
    }
}

/// A shared, empty `pnpm-workspace.yaml`-shaped map. Returned as the
/// default for `ResolveCtx::global_config_yaml` (and any other
/// yaml-map source) when the source is absent — lets construction sites
/// and tests fill the field without allocating a throwaway `BTreeMap`.
pub fn empty_yaml_map() -> &'static std::collections::BTreeMap<String, yaml_serde::Value> {
    static EMPTY: OnceLock<std::collections::BTreeMap<String, yaml_serde::Value>> = OnceLock::new();
    EMPTY.get_or_init(std::collections::BTreeMap::new)
}

/// Embedder-supplied setting defaults, registered once at startup by an
/// embedding host. Standalone aube never registers any, so this stays empty
/// and the per-setting built-in defaults from `settings.toml` apply. Each
/// entry is a `(canonical_setting_name, raw_value)` pair, parsed by the same
/// type-specific readers the file sources use.
static EMBEDDER_DEFAULTS: OnceLock<Vec<(String, String)>> = OnceLock::new();

/// Register embedder default settings. Idempotent — the first registration
/// wins. Not part of standalone aube's path; an embedder calls this (via the
/// library entry point) before any command resolves settings.
pub fn set_embedder_defaults(defaults: Vec<(String, String)>) {
    let _ = EMBEDDER_DEFAULTS.set(defaults);
}

/// The registered embedder defaults, or an empty slice when none were set.
pub fn embedder_defaults() -> &'static [(String, String)] {
    EMBEDDER_DEFAULTS.get().map_or(&[], Vec::as_slice)
}

/// Process-wide env snapshot. Captured once on first read so every
/// `ResolveCtx` walks the same list without repeating the
/// whole-environment walk. Subprocesses can't mutate the
/// parent env, so a single capture is correct for the lifetime of the
/// CLI process.
static PROCESS_ENV: std::sync::LazyLock<Vec<(String, String)>> =
    std::sync::LazyLock::new(aube_util::env::utf8_vars);

/// Snapshot the process environment into a `(name, value)` list the
/// resolver can walk. Filtering happens at lookup time against the
/// setting's declared `env_vars` aliases, so this captures everything
/// upfront and lets the metadata decide what's relevant.
///
/// First caller in the process triggers the underlying
/// [`aube_util::env::utf8_vars`] walk; subsequent callers get a cheap `Vec`
/// clone of the cached snapshot. The clone keeps the existing `Vec<(String, String)>` API
/// surface; callers that want zero-alloc access can read [`process_env`]
/// directly.
pub fn capture_env() -> Vec<(String, String)> {
    PROCESS_ENV.clone()
}

/// Borrowed view of the process-wide env snapshot. Callers that only
/// need to read should prefer this over [`capture_env`] — no Vec
/// clone, no per-entry String clone.
pub fn process_env() -> &'static [(String, String)] {
    PROCESS_ENV.as_slice()
}

/// Typed per-setting accessors generated at build time from
/// `settings.toml`. One function per scalar setting (`bool`,
/// `string`/`path`/`url`, quoted-union enum, `int`, `list<string>`). The
/// function signature *is* the type check — `auto_install_peers`
/// returns `bool`, `store_dir` returns `Option<String>`, and
/// calling either on the wrong type is a compile error.
///
/// Default precedence, high-to-low:
///
/// ```text
/// cli > env
///     > project_config     (embedder-owned project settings)
///     > workspace_yaml      (pnpm-workspace.yaml / aube-workspace.yaml)
///     > global_config_yaml  (<configDir>/config.yaml, pnpm v11, pnpm-incumbent only)
///     > project_aube_config (<cwd>/.config/aube/config.toml)
///     > project_npmrc       (<cwd>/.npmrc + npmrcAuthFile)
///     > user_aube_config    (~/.config/aube/config.toml)
///     > user_npmrc          (~/.npmrc + pnpm auth.ini)
/// ```
///
/// Managed config is deliberately not listed in this chain. It is a
/// final hardening pass that can only strengthen settings marked with
/// a `managedPolicy` in `settings.toml`; unmanaged settings ignore it.
///
/// Two principles drive the file-source ordering:
///
/// - **YAML-over-`.npmrc` (pnpm parity)**: `workspace_yaml` and
///   `global_config_yaml` outrank `.npmrc`. A project
///   `pnpm-workspace.yaml` setting is not silently shadowed by a stale
///   `.npmrc` entry. (Both YAML maps are empty unless pnpm is the
///   provable incumbent, so under a non-pnpm project this is inert.)
/// - **Scope locality + aube authority** (below the YAMLs): project-scope
///   beats user-scope, and within a scope aube's own `config.toml`
///   beats `.npmrc` so values written via `aube config set` aren't
///   shadowed by leftover entries other tools (npm, pnpm, yarn) read.
///
/// The per-setting `precedence` override in `settings.toml` reorders
/// the file-based sources but cannot demote `cli` or `env` off the
/// top — CLI flags and environment variables always win. Bare names
/// `npmrc` and `aubeConfig` in a `precedence` list expand to their
/// project+user pair (project first); use the scope-qualified names
/// `projectNpmrc`/`userNpmrc`/`projectAubeConfig`/`userAubeConfig` for
/// fine-grained control.
///
/// Settings with concrete parseable defaults return the defaulted
/// value directly; settings whose default is undefined or contextual
/// still return `Option<T>`.
pub mod resolved {
    use super::ResolveCtx;
    include!(concat!(env!("OUT_DIR"), "/settings_resolved.rs"));
}

/// Resolve a `bool` setting by walking its declared `.npmrc` source
/// keys in reverse order (so a later `.npmrc` entry overrides an
/// earlier one). Returns `None` if the metadata entry doesn't exist,
/// the setting isn't a bool, or no source key was found in `entries`.
///
/// `entries` is one of the per-scope slices from
/// [`crate::ResolveCtx`] (e.g. `project_npmrc` or `user_npmrc`).
/// Within a single scope, iterating from the end gives last-write-wins
/// over duplicate keys.
pub(crate) fn bool_from_npmrc(setting: &str, entries: &[(String, String)]) -> Option<bool> {
    let meta = meta::find(setting)?;
    if meta.type_ != "bool" {
        return None;
    }
    for (key, raw) in entries.iter().rev() {
        if meta.npmrc_keys.contains(&key.as_str())
            && let Some(v) = parse_bool(raw)
        {
            return Some(v);
        }
    }
    None
}

/// Resolve a `string` setting by walking its declared `.npmrc` source
/// keys in reverse order. Mirrors [`bool_from_npmrc`] but returns the
/// raw value verbatim — trimming and further interpretation are left
/// to the caller, since "string" settings (e.g. `nodeVersion`,
/// registry URLs) have per-setting normalization rules.
pub fn string_from_npmrc(setting: &str, entries: &[(String, String)]) -> Option<String> {
    let meta = meta::find(setting)?;
    if !is_stringish(meta.type_) {
        return None;
    }
    for (key, raw) in entries.iter().rev() {
        if meta.npmrc_keys.contains(&key.as_str()) && names_a_value(meta, raw) {
            return Some(raw.clone());
        }
    }
    None
}

/// Whether `raw` is a value of `meta`. A blank path is none: joined to the
/// project it would be the project itself, and an install or `prune` deletes
/// what it finds in `modulesDir` and `virtualStoreDir`.
fn names_a_value(meta: &meta::SettingMeta, raw: &str) -> bool {
    meta.type_ != "path" || !raw.trim().is_empty()
}

/// Whether the workspace-YAML source family is suppressed for this
/// setting. The single choke point for the
/// `read_layout_from_workspace_yaml` posture: an embedder that owns
/// `node_modules` layout itself drops the YAML source for the
/// `layout`-flagged settings, leaving every other source — and every
/// other setting — untouched. The `meta.layout` test comes first so the
/// non-layout majority never pays for the context read.
///
/// Public because `aube config`'s reporting path flattens the YAML map
/// itself instead of going through the resolvers below; it must report
/// what an install would actually use, so it shares this predicate
/// rather than reimplementing the rule.
pub fn workspace_yaml_suppressed(meta: &meta::SettingMeta) -> bool {
    meta.layout && !aube_util::engine_context().read_layout_from_workspace_yaml
}

/// Resolve a `bool` setting from a raw `pnpm-workspace.yaml` map,
/// walking the declared `sources.workspaceYaml` aliases. Returns
/// `None` if no alias is present in the map, the setting isn't a
/// bool, or the value isn't a boolean (or boolean-like string).
///
/// Aliases are walked in the order they appear in
/// `workspace_yaml_keys`; pnpm files don't permit duplicate top-level
/// keys, so precedence among aliases within one file is moot —
/// whichever one is present wins.
pub(crate) fn bool_from_workspace_yaml(
    setting: &str,
    raw: &std::collections::BTreeMap<String, yaml_serde::Value>,
) -> Option<bool> {
    let meta = meta::find(setting)?;
    if meta.type_ != "bool" || workspace_yaml_suppressed(meta) {
        return None;
    }
    for key in meta.workspace_yaml_keys {
        let Some(val) = workspace_yaml_value(raw, key) else {
            continue;
        };
        match val {
            yaml_serde::Value::Bool(b) => return Some(*b),
            yaml_serde::Value::String(s) => {
                if let Some(b) = parse_bool(s) {
                    return Some(b);
                }
            }
            _ => {}
        }
    }
    None
}

/// Resolve a `string` setting from a raw `pnpm-workspace.yaml` map,
/// walking the declared `sources.workspaceYaml` aliases. Returns
/// `None` if no alias is present in the map, the setting isn't a
/// string, or the value is not a YAML string/number/bool scalar.
///
/// Non-string scalars (numbers, booleans) are coerced to their
/// lexical form. Complex values (sequences, mappings) return `None`
/// rather than a bogus rendering.
pub fn string_from_workspace_yaml(
    setting: &str,
    raw: &std::collections::BTreeMap<String, yaml_serde::Value>,
) -> Option<String> {
    let meta = meta::find(setting)?;
    if !is_stringish(meta.type_) || workspace_yaml_suppressed(meta) {
        return None;
    }
    for key in meta.workspace_yaml_keys {
        let Some(val) = workspace_yaml_value(raw, key) else {
            continue;
        };
        match val {
            yaml_serde::Value::String(s) if names_a_value(meta, s) => return Some(s.clone()),
            yaml_serde::Value::Number(n) => return Some(n.to_string()),
            yaml_serde::Value::Bool(b) => return Some(b.to_string()),
            _ => {}
        }
    }
    None
}

/// True if this setting's declared type is one the generic string
/// helpers should accept: `string`, `path`, or an enum-style union
/// literal like `"highest" | "time-based"`. Mirrors the type set the
/// build-time generator emits as `Option<String>` accessors.
fn is_stringish(ty: &str) -> bool {
    matches!(ty, "string" | "path" | "url") || ty.starts_with('"')
}

/// Resolve an `int` setting from `.npmrc` entries, parsed as `u64`.
/// Mirrors [`bool_from_npmrc`].
pub(crate) fn u64_from_npmrc(setting: &str, entries: &[(String, String)]) -> Option<u64> {
    let meta = meta::find(setting)?;
    if meta.type_ != "int" {
        return None;
    }
    for (key, raw) in entries.iter().rev() {
        if meta.npmrc_keys.contains(&key.as_str())
            && let Ok(v) = raw.trim().parse::<u64>()
        {
            return Some(v);
        }
    }
    None
}

/// Resolve an `int` setting from a raw `pnpm-workspace.yaml` map.
/// Accepts YAML integers and stringified numbers.
pub(crate) fn u64_from_workspace_yaml(
    setting: &str,
    raw: &std::collections::BTreeMap<String, yaml_serde::Value>,
) -> Option<u64> {
    let meta = meta::find(setting)?;
    if meta.type_ != "int" || workspace_yaml_suppressed(meta) {
        return None;
    }
    for key in meta.workspace_yaml_keys {
        let Some(val) = workspace_yaml_value(raw, key) else {
            continue;
        };
        match val {
            yaml_serde::Value::Number(n) => {
                if let Some(u) = n.as_u64() {
                    return Some(u);
                }
            }
            yaml_serde::Value::String(s) => {
                if let Ok(u) = s.trim().parse::<u64>() {
                    return Some(u);
                }
            }
            _ => {}
        }
    }
    None
}

/// Fold one `.npmrc` file's list lines the way npm's `ini` parser builds a
/// list: every `key[]=` line appends one element, and once a key is a list its
/// plain `key=` lines append too. Each list setting written that way becomes one
/// `key[]=` entry holding a JSON array, where the last of its lines stood, so a
/// later file still replaces it whole. The `[]` stays on the key so a reader can
/// tell the list from a plain value that only looks like one: pnpm reads
/// `public-hoist-pattern=["a"]` as a single pattern. pnpm documents the `[]`
/// form (`public-hoist-pattern[]=*eslint*`). Keys that name no list setting,
/// such as `ca[]`, are left as they are.
pub fn fold_npmrc_lists(entries: Vec<(String, String)>) -> Vec<(String, String)> {
    let setting_of = |key: &str| {
        let key = crate::meta::npmrc_base_key(key);
        meta::all()
            .find(|m| m.type_ == "list<string>" && m.npmrc_keys.contains(&key))
            .map(|m| m.name)
    };
    let lists: std::collections::BTreeSet<&str> = entries
        .iter()
        .filter(|(key, _)| key.ends_with("[]"))
        .filter_map(|(key, _)| setting_of(key))
        .collect();
    if lists.is_empty() {
        return entries;
    }
    let listed = |key: &str| setting_of(key).filter(|name| lists.contains(name));
    let mut items: std::collections::BTreeMap<&str, (Vec<String>, usize)> = Default::default();
    for (i, (key, value)) in entries.iter().enumerate() {
        if let Some(name) = listed(key) {
            let list = items.entry(name).or_default();
            list.0.push(value.clone());
            list.1 = i;
        }
    }
    entries
        .into_iter()
        .enumerate()
        .filter_map(|(i, (key, value))| {
            let Some(name) = listed(&key) else {
                return Some((key, value));
            };
            let (list, last) = &items[name];
            (*last == i).then(|| {
                let json = serde_json::to_string(list).unwrap_or_default();
                (format!("{}[]", crate::meta::npmrc_base_key(&key)), json)
            })
        })
        .collect()
}

/// The `.npmrc` entry that sets the list `setting`, last one winning: its key,
/// `[]` included when [`fold_npmrc_lists`] built it, and its value.
pub fn npmrc_list_entry<'a>(
    setting: &str,
    entries: &'a [(String, String)],
) -> Option<(&'a str, &'a str)> {
    let meta = meta::find(setting)?;
    if meta.type_ != "list<string>" {
        return None;
    }
    entries
        .iter()
        .rev()
        .find(|(key, _)| meta.npmrc_keys.contains(&crate::meta::npmrc_base_key(key)))
        .map(|(key, raw)| (key.as_str(), raw.as_str()))
}

/// The items of a list setting's `.npmrc` entry. A `key[]` entry is the list
/// [`fold_npmrc_lists`] built. A plain value is one element when `verbatim`, as
/// pnpm reads it, and otherwise a JSON-ish or comma-separated list.
pub fn npmrc_list_entry_items(key: &str, raw: &str, verbatim: bool) -> Vec<String> {
    if key.ends_with("[]") {
        return serde_json::from_str(raw).unwrap_or_else(|_| parse_string_list(raw));
    }
    if !verbatim {
        return parse_string_list(raw);
    }
    let raw = raw.trim();
    if raw.is_empty() {
        Vec::new()
    } else {
        vec![raw.to_string()]
    }
}

/// Lists whose plain `.npmrc` value splits on its commas even under
/// `npmrc_lists_verbatim`. Nub's age gate recorded its exclusions in `.npmrc`
/// as one comma list, pnpm projects included, so keeping that line whole would
/// drop every exclusion in it.
const NPMRC_COMMA_LISTS: &[&str] = &["minimumReleaseAgeExclude"];

/// [`npmrc_list_entry_items`] for `setting` under the engine context's
/// `npmrc_lists_verbatim`.
pub fn npmrc_list_items(setting: &str, key: &str, raw: &str) -> Vec<String> {
    let verbatim =
        aube_util::engine_context().npmrc_lists_verbatim && !NPMRC_COMMA_LISTS.contains(&setting);
    npmrc_list_entry_items(key, raw, verbatim)
}

/// Resolve a `list<string>` setting from `.npmrc` entries. A plain value is a
/// JSON-ish array (`["a","b"]`) or a comma-separated bare string (`a,b`).
pub(crate) fn string_list_from_npmrc(
    setting: &str,
    entries: &[(String, String)],
) -> Option<Vec<String>> {
    let (key, raw) = npmrc_list_entry(setting, entries)?;
    Some(npmrc_list_entry_items(key, raw, false))
}

/// Resolve a `list<string>` setting from a `.npmrc` file's entries, read by
/// [`npmrc_list_items`].
pub(crate) fn string_list_from_ini(
    setting: &str,
    entries: &[(String, String)],
) -> Option<Vec<String>> {
    let (key, raw) = npmrc_list_entry(setting, entries)?;
    Some(npmrc_list_items(setting, key, raw))
}

/// `entries` with each folded list keyed by its setting again, for a reader
/// that shows the files rather than resolving them.
pub fn unbracket_npmrc_lists(entries: Vec<(String, String)>) -> Vec<(String, String)> {
    entries
        .into_iter()
        .map(|(key, raw)| {
            let base = crate::meta::npmrc_base_key(&key);
            let folded = base.len() != key.len()
                && meta::all().any(|m| m.type_ == "list<string>" && m.npmrc_keys.contains(&base));
            (if folded { base.to_string() } else { key }, raw)
        })
        .collect()
}

/// Resolve a `list<string>` setting from a raw workspace yaml map.
/// Accepts YAML sequences of strings, or a single string that gets
/// parsed with [`parse_string_list`] (for pnpm-compat YAML files
/// that stringify the list).
pub(crate) fn string_list_from_workspace_yaml(
    setting: &str,
    raw: &std::collections::BTreeMap<String, yaml_serde::Value>,
) -> Option<Vec<String>> {
    let meta = meta::find(setting)?;
    if meta.type_ != "list<string>" || workspace_yaml_suppressed(meta) {
        return None;
    }
    for key in meta.workspace_yaml_keys {
        let Some(val) = workspace_yaml_value(raw, key) else {
            continue;
        };
        match val {
            yaml_serde::Value::Sequence(seq) => {
                let items: Vec<String> = seq
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                return Some(items);
            }
            yaml_serde::Value::String(s) => return Some(parse_string_list(s)),
            _ => {}
        }
    }
    None
}

pub fn workspace_yaml_value<'a>(
    raw: &'a std::collections::BTreeMap<String, yaml_serde::Value>,
    key: &str,
) -> Option<&'a yaml_serde::Value> {
    let mut parts = key.split('.');
    let first = parts.next()?;
    let mut value = raw.get(first)?;
    for part in parts {
        let yaml_serde::Value::Mapping(map) = value else {
            return None;
        };
        value = map.get(yaml_serde::Value::String(part.to_string()))?;
    }
    Some(value)
}

fn raw_from_env<'a>(meta: &meta::SettingMeta, env: &'a [(String, String)]) -> Option<&'a str> {
    env_alias_hit(meta, env).map(|(_, raw)| raw)
}

/// Which declared `sources.env` alias supplies `meta`'s value, and the raw
/// value it carries. The typed accessors want only the value; provenance
/// reporters ([`env_source`]) want the alias as well, so both read the answer
/// off this one walk rather than each keeping their own idea of the order.
fn env_alias_hit<'a>(
    meta: &meta::SettingMeta,
    env: &'a [(String, String)],
) -> Option<(&'static str, &'a str)> {
    if meta::is_pnpm_only(meta.name) {
        return None;
    }
    for alias in meta.env_vars.iter().rev() {
        // Gate the tool-branded alias (`AUBE_<NAME>`) on the active embedder's
        // `env_prefix`: standalone aube (`Some("AUBE")`) reads it as before, an
        // embedder with `None` reads no branded settings env vars. The neutral
        // `npm_config_*` / `NPM_CONFIG_*` aliases and bare external vars are
        // never gated. `env_prefix` is the single binary switch for the whole
        // branded-env settings surface.
        if !aube_util::env::branded_env_alias_enabled(alias) {
            continue;
        }
        for (key, raw) in env.iter().rev() {
            if key == alias {
                return Some((alias, raw));
            }
        }
    }
    None
}

/// The env alias currently supplying `setting`'s value, and that value.
///
/// Walks the declared aliases in the same order and under the same brand gate
/// as the typed accessors, so a caller reporting where a value came from
/// cannot disagree with the resolver about which variable won. `None` means
/// the environment does not set this setting at all — an unknown setting name
/// answers the same way.
pub fn env_source<'a>(
    setting: &str,
    env: &'a [(String, String)],
) -> Option<(&'static str, &'a str)> {
    env_alias_hit(meta::find(setting)?, env)
}

/// Resolve a `bool` setting from a captured environment snapshot,
/// walking the declared `sources.env` aliases in reverse priority order.
/// Returns `None` on unknown setting, wrong type, or unparseable value.
pub(crate) fn bool_from_env(setting: &str, env: &[(String, String)]) -> Option<bool> {
    let meta = meta::find(setting)?;
    if meta.type_ != "bool" {
        return None;
    }
    raw_from_env(meta, env).and_then(parse_bool)
}

/// Resolve a `string` setting from a captured environment snapshot.
pub fn string_from_env(setting: &str, env: &[(String, String)]) -> Option<String> {
    let meta = meta::find(setting)?;
    if !is_stringish(meta.type_) {
        return None;
    }
    raw_from_env(meta, env)
        .filter(|raw| names_a_value(meta, raw))
        .map(ToOwned::to_owned)
}

/// Resolve an `int` setting from a captured environment snapshot.
pub(crate) fn u64_from_env(setting: &str, env: &[(String, String)]) -> Option<u64> {
    let meta = meta::find(setting)?;
    if meta.type_ != "int" {
        return None;
    }
    raw_from_env(meta, env).and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// Resolve a `list<string>` setting from a captured environment
/// snapshot. Accepts the same stringified forms as `.npmrc`.
pub(crate) fn string_list_from_env(setting: &str, env: &[(String, String)]) -> Option<Vec<String>> {
    let meta = meta::find(setting)?;
    if meta.type_ != "list<string>" {
        return None;
    }
    raw_from_env(meta, env).map(parse_string_list)
}

/// True if the user-supplied CLI key targets `meta`. Matches against
/// the declared `sources.cli` aliases first (preserving exact behavior
/// for command-specific flags) and then falls back to the canonical
/// pnpm name in either kebab- or camelCase form so generic
/// `--config.<key>` overrides resolve regardless of which spelling the
/// user typed.
fn cli_key_matches(key: &str, meta: &meta::SettingMeta) -> bool {
    if meta.cli_flags.contains(&key) {
        return true;
    }
    if key == meta.name {
        return true;
    }
    to_kebab_case(key) == to_kebab_case(meta.name)
}

/// Lower-case kebab form of a setting / flag identifier. Splits on
/// `-`, `_`, dotted-path segments, and lowercase→UPPER transitions so
/// callers can compare `strict-dep-builds`, `strictDepBuilds`,
/// `STRICT_DEP_BUILDS`, and `strict_dep_builds` interchangeably. Dots
/// are preserved so nested settings like
/// `peerDependencyRules.ignoreMissing` keep their path structure.
///
/// Consecutive uppercase runs (e.g. `XMLConfig`) are collapsed to a
/// single lowercase token (`xmlconfig`), matching the auto-alias
/// generator in `aube-settings/build.rs`. No pnpm setting today contains
/// an internal acronym, so the imperfection is invisible in practice; if
/// one is ever added, the synthesized npmrc alias and this matcher have
/// to evolve together.
pub fn to_kebab_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_lower = false;
    for c in s.chars() {
        if c == '_' || c == '-' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            prev_lower = false;
        } else if c == '.' {
            out.push('.');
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

/// Walk the per-callsite `cli` slice (newest entry first), then the
/// process-global `--config.<key>` overrides. The `accept` predicate
/// lets typed callers (`bool`, `int`) keep scanning past an unparseable
/// value so a later valid duplicate still wins — matching the original
/// per-source loops. String / string-list callers pass `|_| true`; the
/// global overrides have `'static` storage so the merged lifetime is
/// whichever `cli` borrow the caller passed in.
fn cli_raw_for<'a>(
    meta: &meta::SettingMeta,
    cli: &'a [(String, String)],
    accept: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    for (key, raw) in cli.iter().rev() {
        if cli_key_matches(key, meta) && accept(raw.as_str()) {
            return Some(raw.as_str());
        }
    }
    let global = GLOBAL_CLI_OVERRIDES.read();
    let global = global.unwrap_or_else(PoisonError::into_inner);
    let mut global = global.iter().rev();
    let found = global.find(|(key, raw)| cli_key_matches(key, meta) && accept(raw));
    found.map(|(_, raw)| *raw)
}

/// Resolve a `bool` setting from a parsed CLI flag bag. The bag
/// entries are whatever each command extracts from its clap struct
/// before building the `ResolveCtx`. Keys may be either an alias
/// declared in `sources.cli` or the canonical setting name (in any
/// reasonable case form), so generic `--config.<key>` overrides reach
/// every setting without per-flag wiring. An unparseable value (e.g.
/// `--config.strictDepBuilds=notabool`) is skipped rather than masking
/// an earlier valid entry — caller still gets `None` if every match is
/// invalid, matching how `bool_from_npmrc` handles the same case.
pub fn bool_from_cli(setting: &str, cli: &[(String, String)]) -> Option<bool> {
    let meta = meta::find(setting)?;
    if meta.type_ != "bool" {
        return None;
    }
    cli_raw_for(meta, cli, |raw| parse_bool(raw).is_some()).and_then(parse_bool)
}

/// Resolve a `string` setting from a parsed CLI flag bag.
pub fn string_from_cli(setting: &str, cli: &[(String, String)]) -> Option<String> {
    let meta = meta::find(setting)?;
    if !is_stringish(meta.type_) {
        return None;
    }
    cli_raw_for(meta, cli, |raw| names_a_value(meta, raw)).map(ToOwned::to_owned)
}

/// Resolve an `int` setting from a parsed CLI flag bag.
pub(crate) fn u64_from_cli(setting: &str, cli: &[(String, String)]) -> Option<u64> {
    let meta = meta::find(setting)?;
    if meta.type_ != "int" {
        return None;
    }
    cli_raw_for(meta, cli, |raw| raw.trim().parse::<u64>().is_ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

/// Resolve a `list<string>` setting from a parsed CLI flag bag.
pub(crate) fn string_list_from_cli(setting: &str, cli: &[(String, String)]) -> Option<Vec<String>> {
    let meta = meta::find(setting)?;
    if meta.type_ != "list<string>" {
        return None;
    }
    cli_raw_for(meta, cli, |_| true).map(parse_string_list)
}

fn managed_raw(setting: &str) -> Option<&'static str> {
    meta::find(setting)
        .and_then(|meta| (!meta.managed_policy.is_empty()).then_some(meta.managed_policy))
}

fn managed_values(setting: &str, entries: &[(String, String)]) -> Vec<String> {
    let Some(meta) = meta::find(setting) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter(|(key, _)| key.as_str() == meta.name || meta.npmrc_keys.contains(&key.as_str()))
        .map(|(_, raw)| raw.clone())
        .collect()
}

pub(crate) fn apply_managed_bool(
    setting: &str,
    local: Option<bool>,
    managed_entries_: &[(String, String)],
) -> Option<bool> {
    let Some(policy) = managed_raw(setting) else {
        return local;
    };
    let valid_managed: Vec<bool> = managed_values(setting, managed_entries_)
        .into_iter()
        .filter_map(|raw| parse_bool(&raw))
        .collect();
    if valid_managed.is_empty() {
        return local;
    }
    let enforced = match policy {
        "trueWins" if valid_managed.iter().any(|v| *v) => true,
        "falseWins" if valid_managed.iter().any(|v| !*v) => false,
        _ => return local,
    };
    if local.is_some_and(|v| v != enforced) {
        warn_managed_enforced(setting);
    }
    Some(enforced)
}

pub(crate) fn apply_managed_u64(
    setting: &str,
    local: Option<u64>,
    managed_entries_: &[(String, String)],
) -> Option<u64> {
    let Some(policy) = managed_raw(setting) else {
        return local;
    };
    let Some(managed) = managed_values(setting, managed_entries_)
        .into_iter()
        .filter_map(|raw| raw.trim().parse::<u64>().ok())
        .max()
    else {
        return local;
    };
    let enforced = match policy {
        "max" => local.map_or(managed, |v| v.max(managed)),
        _ => return local,
    };
    if local.is_some_and(|v| v != enforced) {
        warn_managed_enforced(setting);
    }
    Some(enforced)
}

pub(crate) fn apply_managed_string(
    setting: &str,
    local: Option<String>,
    managed_entries_: &[(String, String)],
) -> Option<String> {
    let Some(policy) = managed_raw(setting) else {
        return local;
    };
    let managed_values = managed_values(setting, managed_entries_);
    if managed_values.is_empty() {
        return local;
    }
    if policy == "managedWins" {
        let managed = managed_values[0].clone();
        if local.as_deref().is_some_and(|v| v != managed) {
            warn_managed_enforced(setting);
        }
        return Some(managed);
    }
    let Some(rank_spec) = policy.strip_prefix("ranked:") else {
        return local;
    };
    let Some((managed, managed_rank)) = managed_values
        .into_iter()
        .filter_map(|raw| ranked_value(rank_spec, &raw).map(|rank| (raw, rank)))
        .max_by_key(|(_, rank)| *rank)
    else {
        return local;
    };
    let local_rank = local.as_deref().and_then(|v| ranked_value(rank_spec, v));
    if local_rank.is_none_or(|rank| managed_rank > rank) {
        if local.is_some() {
            warn_managed_enforced(setting);
        }
        Some(managed)
    } else {
        local
    }
}

pub(crate) fn apply_managed_string_list(
    setting: &str,
    local: Option<Vec<String>>,
    managed_entries_: &[(String, String)],
) -> Option<Vec<String>> {
    let Some(policy) = managed_raw(setting) else {
        return local;
    };
    if policy != "managedWins" {
        return local;
    }
    let mut managed_lists = managed_values(setting, managed_entries_)
        .into_iter()
        .map(|raw| parse_string_list(&raw));
    let Some(mut managed) = managed_lists.next() else {
        return local;
    };
    for list in managed_lists {
        managed.retain(|item| list.contains(item));
    }
    if local
        .as_ref()
        .is_some_and(|v| v.iter().any(|item| !managed.contains(item)))
    {
        warn_managed_enforced(setting);
    }
    Some(managed)
}

/// Apply managed hardening to a raw scalar/list setting value for dynamic
/// callers such as `aube config get/list`.
pub fn apply_managed_raw(
    setting: &str,
    local: Option<String>,
    managed_entries: &[(String, String)],
) -> Option<String> {
    let meta = meta::find(setting)?;
    match meta.type_ {
        "bool" => {
            let local = local.as_deref().and_then(parse_bool);
            apply_managed_bool(setting, local, managed_entries).map(|v| v.to_string())
        }
        "int" => {
            let local = local.and_then(|raw| raw.trim().parse::<u64>().ok());
            apply_managed_u64(setting, local, managed_entries).map(|v| v.to_string())
        }
        "list<string>" => {
            let local = local.map(|raw| parse_string_list(&raw));
            apply_managed_string_list(setting, local, managed_entries).map(|v| v.join(","))
        }
        ty if is_stringish(ty) => apply_managed_string(setting, local, managed_entries),
        _ => local,
    }
}

fn ranked_value(rank_spec: &str, raw: &str) -> Option<usize> {
    let normalized = raw.trim().to_ascii_lowercase();
    rank_spec
        .split('<')
        .position(|value| value.trim() == normalized)
}

fn warn_managed_enforced(setting: &str) {
    tracing::warn!(
        code = aube_codes::warnings::WARN_AUBE_MANAGED_CONFIG_ENFORCED,
        "managed config enforced `{setting}` and ignored a weaker local/env/CLI value"
    );
}

/// Parse a pnpm/npm-style stringified list. Accepts a JSON-ish array
/// `["a","b"]` or a plain comma-separated list `a,b,c`. Empty entries
/// and surrounding whitespace/quotes are trimmed.
fn parse_string_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if let Ok(items) = serde_json::from_str::<Vec<String>>(trimmed) {
        return items;
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .split(',')
            .map(|s| {
                s.trim()
                    .trim_matches(|c: char| c == '"' || c == '\'')
                    .to_string()
            })
            .filter(|s| !s.is_empty())
            .collect();
    }
    trimmed
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse a `.npmrc`-style boolean. npm/pnpm accept `true`/`false` and
/// the shell-style `"1"` / `"0"`. Anything else returns `None` so the
/// caller's default takes over.
///
/// Public so `aube-registry` and any other crate that hand-parses
/// `.npmrc` scalar values can share the same accept-set — a future
/// tweak (e.g. accepting `yes`/`no`) lands in one place.
pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn workspace_yaml_value_resolves_dotted_paths() {
        let raw: BTreeMap<String, yaml_serde::Value> =
            yaml_serde::from_str("outer:\n  inner:\n    key: value\n").unwrap();

        assert_eq!(
            workspace_yaml_value(&raw, "outer.inner.key").and_then(|v| v.as_str()),
            Some("value")
        );
        assert!(workspace_yaml_value(&raw, "outer.missing.key").is_none());
    }

    #[test]
    fn resolves_auto_install_peers_kebab_case() {
        let e = entries(&[("auto-install-peers", "false")]);
        assert_eq!(bool_from_npmrc("autoInstallPeers", &e), Some(false));
    }

    #[test]
    fn resolves_auto_install_peers_camel_case() {
        // settings.toml lists both spellings in sources.npmrc.
        let e = entries(&[("autoInstallPeers", "true")]);
        assert_eq!(bool_from_npmrc("autoInstallPeers", &e), Some(true));
    }

    #[test]
    fn resolves_package_manager_strict_kebab_case() {
        // pnpm's `.npmrc` convention is kebab-case. Real-world yarn/npm
        // projects that want to bypass the guardrail need the kebab
        // spelling to work. `packageManagerStrict` is a tri-state
        // (`off` | `warn` | `error`) with bool spellings accepted for
        // back-compat, so the accessor returns a raw string.
        let e = entries(&[("package-manager-strict", "false")]);
        assert_eq!(
            string_from_npmrc("packageManagerStrict", &e),
            Some("false".to_string())
        );
    }

    #[test]
    fn resolves_package_manager_strict_camel_case() {
        let e = entries(&[("packageManagerStrict", "warn")]);
        assert_eq!(
            string_from_npmrc("packageManagerStrict", &e),
            Some("warn".to_string())
        );
    }

    #[test]
    fn resolves_package_manager_strict_version_kebab_case() {
        let e = entries(&[("package-manager-strict-version", "true")]);
        assert_eq!(
            bool_from_npmrc("packageManagerStrictVersion", &e),
            Some(true)
        );
    }

    #[test]
    fn resolves_git_shallow_hosts_kebab_case() {
        // pnpm's `.npmrc` convention is kebab-case; settings.toml
        // must list both spellings so projects copied from a pnpm
        // setup keep working without a rename.
        let e = entries(&[("git-shallow-hosts", "[example.invalid, other.test]")]);
        assert_eq!(
            string_list_from_npmrc("gitShallowHosts", &e),
            Some(vec![
                "example.invalid".to_string(),
                "other.test".to_string(),
            ])
        );
    }

    #[test]
    fn bracketed_npmrc_lines_fold_into_one_list_per_file() {
        // As in npm's `ini`, a plain line beside `key[]` lines joins the list,
        // and no element is split on its commas.
        let root = fold_npmrc_lists(entries(&[
            ("public-hoist-pattern", "*prettier*"),
            ("registry", "https://registry.npmjs.org/"),
            ("public-hoist-pattern[]", "@types/{a,b}"),
            ("ca[]", "pem"),
        ]));
        assert_eq!(
            root,
            entries(&[
                ("registry", "https://registry.npmjs.org/"),
                ("public-hoist-pattern[]", r#"["*prettier*","@types/{a,b}"]"#),
                ("ca[]", "pem"),
            ])
        );
        assert_eq!(
            string_list_from_npmrc("publicHoistPattern", &root),
            Some(vec!["*prettier*".to_string(), "@types/{a,b}".to_string()])
        );
        // A later file's value replaces the whole list.
        let mut layered = root;
        layered.extend(fold_npmrc_lists(entries(&[(
            "public-hoist-pattern",
            "member-a",
        )])));
        assert_eq!(
            string_list_from_npmrc("publicHoistPattern", &layered),
            Some(vec!["member-a".to_string()])
        );
    }

    #[test]
    fn a_verbatim_npmrc_value_is_one_element() {
        let one = |raw: &str| npmrc_list_entry_items("public-hoist-pattern", raw, true);
        assert_eq!(one("*is-number*,*kind-of*"), vec!["*is-number*,*kind-of*"]);
        assert_eq!(one(r#"["a","b"]"#), vec![r#"["a","b"]"#]);
        let folded = fold_npmrc_lists(entries(&[
            ("public-hoist-pattern[]", "a,b"),
            ("public-hoist-pattern[]", "c"),
        ]));
        let (key, raw) = npmrc_list_entry("publicHoistPattern", &folded).unwrap();
        assert_eq!(npmrc_list_entry_items(key, raw, true), vec!["a,b", "c"]);
        assert_eq!(
            unbracket_npmrc_lists(folded),
            entries(&[("public-hoist-pattern", r#"["a,b","c"]"#)])
        );
    }

    #[test]
    fn resolves_git_shallow_hosts_camel_case() {
        let e = entries(&[("gitShallowHosts", "example.invalid")]);
        assert_eq!(
            string_list_from_npmrc("gitShallowHosts", &e),
            Some(vec!["example.invalid".to_string()])
        );
    }

    #[test]
    fn returns_none_when_no_key_matches() {
        let e = entries(&[("registry", "https://x.test/")]);
        assert_eq!(bool_from_npmrc("autoInstallPeers", &e), None);
    }

    #[test]
    fn returns_none_for_unknown_setting() {
        let e = entries(&[("auto-install-peers", "false")]);
        assert_eq!(
            bool_from_npmrc("totally-fake-setting", &e),
            None,
            "unknown setting must return None without crashing"
        );
    }

    #[test]
    fn parses_numeric_shell_booleans() {
        assert_eq!(
            bool_from_npmrc("autoInstallPeers", &entries(&[("auto-install-peers", "1")])),
            Some(true)
        );
        assert_eq!(
            bool_from_npmrc("autoInstallPeers", &entries(&[("auto-install-peers", "0")])),
            Some(false)
        );
    }

    #[test]
    fn later_entries_win_over_earlier_ones() {
        // user .npmrc sets false, project .npmrc overrides to true.
        // load_npmrc_entries returns user-first then project-later, so
        // iterating from the end gives the project value.
        let e = entries(&[
            ("auto-install-peers", "false"),
            ("auto-install-peers", "true"),
        ]);
        assert_eq!(bool_from_npmrc("autoInstallPeers", &e), Some(true));
    }

    #[test]
    fn ignores_unparseable_value_and_falls_back() {
        // A garbage value should not poison the lookup — we should
        // fall through to an earlier valid entry.
        let e = entries(&[
            ("auto-install-peers", "false"),
            ("auto-install-peers", "maybe"),
        ]);
        assert_eq!(bool_from_npmrc("autoInstallPeers", &e), Some(false));
    }

    fn raw_yaml(src: &str) -> std::collections::BTreeMap<String, yaml_serde::Value> {
        yaml_serde::from_str(src).expect("test fixture is valid yaml")
    }

    #[test]
    fn workspace_yaml_resolves_bool_field() {
        let m = raw_yaml("autoInstallPeers: false\n");
        assert_eq!(
            bool_from_workspace_yaml("autoInstallPeers", &m),
            Some(false)
        );
    }

    #[test]
    fn workspace_yaml_returns_none_when_absent() {
        let m = raw_yaml("packages:\n  - 'pkgs/*'\n");
        assert_eq!(bool_from_workspace_yaml("autoInstallPeers", &m), None);
    }

    #[test]
    fn workspace_yaml_accepts_stringified_bool() {
        // YAML normally parses bare `true`/`false` as booleans, but a
        // quoted string should still resolve via `parse_bool`.
        let m = raw_yaml("autoInstallPeers: \"false\"\n");
        assert_eq!(
            bool_from_workspace_yaml("autoInstallPeers", &m),
            Some(false)
        );
    }

    #[test]
    fn workspace_yaml_ignores_non_bool_setting() {
        // storeDir is a string setting — the bool helper refuses it.
        let m = raw_yaml("storeDir: /tmp/x\n");
        assert_eq!(bool_from_workspace_yaml("storeDir", &m), None);
    }

    #[test]
    fn workspace_yaml_resolves_string_field() {
        let m = raw_yaml("storeDir: /tmp/my-store\n");
        assert_eq!(
            string_from_workspace_yaml("storeDir", &m),
            Some("/tmp/my-store".to_string())
        );
    }

    #[test]
    fn workspace_yaml_string_ignores_bool_setting() {
        let m = raw_yaml("autoInstallPeers: false\n");
        assert_eq!(string_from_workspace_yaml("autoInstallPeers", &m), None);
    }

    #[test]
    fn workspace_yaml_resolves_save_prefix() {
        // pnpm reads a top-level `savePrefix` from pnpm-workspace.yaml and
        // applies it when writing added deps (`add is-odd` → `~3.0.1`). The
        // `savePrefix` setting declares `sources.workspaceYaml = ["savePrefix"]`
        // so the resolver honors it as a YAML source (above `.npmrc`).
        let m = raw_yaml("savePrefix: \"~\"\npackages: []\n");
        assert_eq!(
            string_from_workspace_yaml("savePrefix", &m),
            Some("~".to_string())
        );
    }

    #[test]
    fn workspace_yaml_resolves_nested_string_list_field() {
        let m = raw_yaml("updateConfig:\n  ignoreDependencies:\n    - is-odd\n    - is-even\n");
        assert_eq!(
            string_list_from_workspace_yaml("updateConfig.ignoreDependencies", &m),
            Some(vec!["is-odd".to_string(), "is-even".to_string()])
        );
    }

    #[test]
    fn generated_accessor_prefers_workspace_yaml_over_npmrc() {
        // pnpm parity (v10.5+/v11): pnpm-workspace.yaml wins over the
        // project `.npmrc` (`files_only` treats the npmrc slice as
        // project-scope).
        let npmrc = entries(&[("auto-install-peers", "false")]);
        let ws = raw_yaml("autoInstallPeers: true\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert!(resolved::auto_install_peers(&ctx));
    }

    #[test]
    fn generated_accessor_falls_through_to_workspace_yaml() {
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws = raw_yaml("autoInstallPeers: false\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert!(!resolved::auto_install_peers(&ctx));
    }

    #[test]
    fn generated_accessor_returns_declared_default_when_no_source_matches() {
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert!(resolved::auto_install_peers(&ctx));
    }

    #[test]
    fn env_resolves_auto_install_peers_via_declared_aliases() {
        // `settings.toml` declares both npm-compatible env spellings.
        // This test guards that the metadata-driven env resolver honors
        // them without any generated alias synthesis.
        let env_lower = vec![(
            "npm_config_auto_install_peers".to_string(),
            "false".to_string(),
        )];
        assert_eq!(bool_from_env("autoInstallPeers", &env_lower), Some(false));
        let env_upper = vec![(
            "NPM_CONFIG_AUTO_INSTALL_PEERS".to_string(),
            "true".to_string(),
        )];
        assert_eq!(bool_from_env("autoInstallPeers", &env_upper), Some(true));
    }

    #[test]
    fn env_resolves_synthesized_pnpm_config_family() {
        // build.rs auto-synthesizes `pnpm_config_<x>` / `PNPM_CONFIG_<X>`
        // from each declared `npm_config_<x>` / `NPM_CONFIG_<X>` alias, so
        // pnpm v11's general-settings env family resolves with no
        // per-setting edit in settings.toml. Default engine context has
        // `read_branded_pnpm_config = true`, so the pnpm-named family is
        // honored (the pnpm-incumbent gate; off-incumbent coverage lives
        // in the gate's own unit test in aube-util).
        let lower = vec![(
            "pnpm_config_auto_install_peers".to_string(),
            "false".to_string(),
        )];
        assert_eq!(bool_from_env("autoInstallPeers", &lower), Some(false));
        let upper = vec![(
            "PNPM_CONFIG_AUTO_INSTALL_PEERS".to_string(),
            "true".to_string(),
        )];
        assert_eq!(bool_from_env("autoInstallPeers", &upper), Some(true));
    }

    #[test]
    fn pnpm_config_env_outranks_npm_config_env() {
        // pnpm's own resolution prefers `pnpm_config_*` over the
        // npm-compat `npm_config_*` fallback. build.rs orders the
        // synthesized pnpm alias after the npm alias it derives from, and
        // `raw_from_env` walks aliases in reverse, so the pnpm spelling
        // wins when both are present.
        let env = entries(&[
            ("npm_config_auto_install_peers", "false"),
            ("pnpm_config_auto_install_peers", "true"),
        ]);
        assert_eq!(bool_from_env("autoInstallPeers", &env), Some(true));
    }

    #[test]
    fn cli_bag_resolves_resolution_mode_string() {
        // `resolutionMode` is a quoted-union (string) setting with a
        // `sources.cli = ["resolution-mode"]` declaration.
        let cli = vec![("resolution-mode".to_string(), "time-based".to_string())];
        assert_eq!(
            string_from_cli("resolutionMode", &cli),
            Some("time-based".to_string())
        );
    }

    #[test]
    fn cli_bag_matches_canonical_name_for_settings_without_declared_cli_alias() {
        // `strictDepBuilds` declares `sources.cli = []`, but generic
        // `--config.<key>` overrides should still reach it via the
        // canonical name in any reasonable case form.
        let kebab = vec![("strict-dep-builds".to_string(), "true".to_string())];
        assert_eq!(bool_from_cli("strictDepBuilds", &kebab), Some(true));

        let camel = vec![("strictDepBuilds".to_string(), "true".to_string())];
        assert_eq!(bool_from_cli("strictDepBuilds", &camel), Some(true));

        let screaming = vec![("STRICT_DEP_BUILDS".to_string(), "false".to_string())];
        assert_eq!(bool_from_cli("strictDepBuilds", &screaming), Some(false));
    }

    #[test]
    fn cli_bag_keeps_existing_alias_match_for_declared_settings() {
        // `verifyStoreIntegrity` declares `sources.cli = ["verify-store-integrity"]`.
        // The exact alias must keep working unchanged.
        let cli = vec![("verify-store-integrity".to_string(), "true".to_string())];
        assert_eq!(bool_from_cli("verifyStoreIntegrity", &cli), Some(true));
    }

    #[test]
    fn cli_bag_falls_through_unparseable_values_to_earlier_valid_entry() {
        // Regression: an unparseable `--config.<key>=garbage` must not
        // mask an earlier valid entry for the same setting. Iteration
        // is reverse, so the later (garbage) entry is visited first;
        // the helper has to keep scanning rather than commit to it.
        let cli = vec![
            ("strictDepBuilds".to_string(), "true".to_string()),
            ("strictDepBuilds".to_string(), "notabool".to_string()),
        ];
        assert_eq!(bool_from_cli("strictDepBuilds", &cli), Some(true));

        let cli = vec![
            ("network-concurrency".to_string(), "8".to_string()),
            ("network-concurrency".to_string(), "garbage".to_string()),
        ];
        assert_eq!(u64_from_cli("networkConcurrency", &cli), Some(8));
    }

    #[test]
    fn cli_beats_env_beats_every_file_source() {
        // CLI and env always win over file sources. This test hits
        // every layer (cli, env, project npmrc, workspace yaml) by
        // setting a unique value at each and asserting the generated
        // accessor returns the CLI value.
        let npmrc = entries(&[("auto-install-peers", "false")]);
        let ws = raw_yaml("autoInstallPeers: false\n");
        let env = vec![(
            "npm_config_auto_install_peers".to_string(),
            "false".to_string(),
        )];
        let cli = vec![("auto-install-peers".to_string(), "true".to_string())];
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &env,
            cli: &cli,
            embedder_defaults: &[],
        };
        assert!(resolved::auto_install_peers(&ctx));
    }

    #[test]
    fn env_wins_over_file_sources_when_cli_empty() {
        let npmrc = entries(&[("auto-install-peers", "false")]);
        let aube_config = entries(&[("autoInstallPeers", "false")]);
        let ws = raw_yaml("autoInstallPeers: false\n");
        let env = vec![(
            "npm_config_auto_install_peers".to_string(),
            "true".to_string(),
        )];
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &aube_config,
            project_npmrc: &npmrc,
            project_config: &[],
            user_aube_config: &aube_config,
            user_npmrc: &npmrc,
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &env,
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(resolved::auto_install_peers(&ctx));
    }

    #[test]
    fn minimum_release_age_honors_per_setting_precedence_override() {
        // `minimumReleaseAge` overrides the default file precedence to
        // `["workspaceYaml", "npmrc"]`. With `aubeConfig` appended at
        // the tail, the effective order is workspaceYaml > npmrc >
        // aubeConfig — workspace YAML wins when present, and
        // `config.toml` is consulted only as a last resort.
        let aube_config = entries(&[("minimumReleaseAge", "2880")]);
        let ws = raw_yaml("minimumReleaseAge: 1440\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &aube_config,
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_release_age(&ctx), 1440);

        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &aube_config,
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_release_age(&ctx), 2880);
    }

    #[test]
    fn minimum_package_age_defaults_to_thirty_days_and_honors_workspace() {
        let ws = raw_yaml("minimumPackageAge: 86400\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_package_age(&ctx), 86_400);

        let empty = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &empty,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_package_age(&ctx), 43_200);
    }

    #[test]
    fn managed_max_policy_enforces_larger_integer() {
        let local = entries(&[("minimumReleaseAge", "0")]);
        let managed = entries(&[("minimumReleaseAge", "1440")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &managed,
            project_aube_config: &local,
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_release_age(&ctx), 1440);
    }

    #[test]
    fn managed_bool_policies_keep_stricter_value() {
        let managed_true = entries(&[("minimumReleaseAgeStrict", "true")]);
        let managed_false = entries(&[("dangerouslyAllowAllBuilds", "false")]);
        let managed_danger_true = entries(&[("dangerouslyAllowAllBuilds", "true")]);
        let local_false = entries(&[("minimumReleaseAgeStrict", "false")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &managed_true,
            project_aube_config: &local_false,
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(resolved::minimum_release_age_strict(&ctx));

        let cli = entries(&[("dangerously-allow-all-builds", "true")]);
        let ctx = ResolveCtx {
            managed_aube_config: &managed_false,
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &cli,
            embedder_defaults: &[],
        };
        assert!(!resolved::dangerously_allow_all_builds(&ctx));
        assert_eq!(
            apply_managed_bool("dangerouslyAllowAllBuilds", None, &managed_danger_true),
            None
        );
        assert_eq!(
            apply_managed_raw("dangerouslyAllowAllBuilds", None, &managed_danger_true),
            None
        );
    }

    #[test]
    fn managed_policies_cannot_weaken_defaults() {
        let managed_age = entries(&[("minimumReleaseAge", "0")]);
        let managed_advisory = entries(&[("advisoryCheck", "off")]);
        let managed_exotic_subdeps = entries(&[("blockExoticSubdeps", "false")]);
        let ws = BTreeMap::new();

        let ctx = ResolveCtx {
            managed_aube_config: &managed_age,
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::minimum_release_age(&ctx), 1440);

        let ctx = ResolveCtx {
            managed_aube_config: &managed_advisory,
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(resolved::advisory_check(&ctx), resolved::AdvisoryCheck::On);

        let ctx = ResolveCtx {
            managed_aube_config: &managed_exotic_subdeps,
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(resolved::block_exotic_subdeps(&ctx));
    }

    #[test]
    fn managed_ranked_policy_picks_strictest_enum() {
        let local = entries(&[("advisoryCheck", "off")]);
        let managed = entries(&[("advisoryCheck", "required")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &managed,
            project_aube_config: &local,
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::advisory_check(&ctx),
            resolved::AdvisoryCheck::Required
        );
    }

    #[test]
    fn managed_list_policy_replaces_local_and_intersects_managed_sources() {
        let local = entries(&[("minimumReleaseAgeExclude", "left-pad,is-odd")]);
        let managed = entries(&[
            ("minimumReleaseAgeExclude", "left-pad,is-even"),
            ("minimumReleaseAgeExclude", "left-pad,is-number"),
        ]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &managed,
            project_aube_config: &local,
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::minimum_release_age_exclude(&ctx),
            Some(vec!["left-pad".to_string()])
        );
    }

    #[test]
    fn user_aube_config_wins_over_user_npmrc_by_default() {
        // Within user-scope, `~/.config/aube/config.toml` outranks
        // `~/.npmrc` so values aube wrote via `aube config set` are
        // authoritative — a leftover entry in `~/.npmrc` (which other
        // tools like npm/pnpm/yarn also read) does not silently shadow
        // them. `autoInstallPeers` has no per-setting precedence
        // override, so it follows the default.
        let user_npmrc = entries(&[("auto-install-peers", "false")]);
        let user_aube_config = entries(&[("autoInstallPeers", "true")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &user_aube_config,
            user_npmrc: &user_npmrc,
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            resolved::auto_install_peers(&ctx),
            "user aube_config=true should win over user npmrc=false"
        );
    }

    #[test]
    fn project_npmrc_wins_over_user_aube_config_by_default() {
        // Locality principle: a project `.npmrc` outranks user-scope
        // `~/.config/aube/config.toml`. A repo-specific override should
        // not be silently shadowed by a user-level aube preference.
        let project_npmrc = entries(&[("auto-install-peers", "false")]);
        let user_aube_config = entries(&[("autoInstallPeers", "true")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &project_npmrc,
            project_config: &[],
            user_aube_config: &user_aube_config,
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            !resolved::auto_install_peers(&ctx),
            "project npmrc=false should win over user aube_config=true"
        );
    }

    #[test]
    fn project_aube_config_wins_over_project_npmrc_by_default() {
        // Within project-scope, `<cwd>/.config/aube/config.toml`
        // outranks `<cwd>/.npmrc` — same authority principle as the
        // user-scope pair.
        let project_npmrc = entries(&[("auto-install-peers", "false")]);
        let project_aube_config = entries(&[("autoInstallPeers", "true")]);
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &project_aube_config,
            project_npmrc: &project_npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            resolved::auto_install_peers(&ctx),
            "project aube_config=true should win over project npmrc=false"
        );
    }

    #[test]
    fn workspace_yaml_wins_over_user_sources_by_default() {
        // `pnpm-workspace.yaml` / `aube-workspace.yaml` live at the
        // project root, so by the scope-locality principle they must
        // outrank both user `.npmrc` and user `config.toml`. Without
        // this, project-scope writes routed to the workspace yaml
        // would be silently shadowed by anything the user has at
        // `~/.config/aube/config.toml` or `~/.npmrc`.
        let user_npmrc = entries(&[("auto-install-peers", "true")]);
        let user_aube_config = entries(&[("autoInstallPeers", "true")]);
        let ws = raw_yaml("autoInstallPeers: false\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &user_aube_config,
            user_npmrc: &user_npmrc,
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            !resolved::auto_install_peers(&ctx),
            "workspace yaml should win over user-scope sources"
        );
    }

    #[test]
    fn workspace_yaml_wins_over_project_npmrc_by_default() {
        // pnpm parity (v10.5+/v11): a project `pnpm-workspace.yaml`
        // setting outranks the same key in the project `.npmrc`. pnpm
        // merges the workspace YAML over the `.npmrc`-derived config
        // (last-write-wins), so a stale `.npmrc` entry must not shadow
        // the workspace YAML. `autoInstallPeers` has no per-setting
        // precedence override, so it exercises the default order.
        let project_npmrc = entries(&[("auto-install-peers", "true")]);
        let ws = raw_yaml("autoInstallPeers: false\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &project_npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            !resolved::auto_install_peers(&ctx),
            "workspace yaml=false should win over project npmrc=true"
        );
    }

    /// `pnpm-workspace.yaml` is the file pnpm actually reads
    /// `registrySupportsTimeField` from — never `.npmrc` — so the yaml source
    /// is what mirroring a pnpm incumbent depends on. Asserts the value
    /// RESOLVES, not merely that the metadata names a real struct field: the
    /// `meta.rs` self-test covers the latter and would pass on a key nothing
    /// ever reads.
    #[test]
    fn registry_supports_time_field_resolves_from_workspace_yaml() {
        let ws = raw_yaml("registrySupportsTimeField: true\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(resolved::registry_supports_time_field(&ctx));
    }

    #[test]
    fn global_config_yaml_wins_over_project_npmrc_by_default() {
        // pnpm v11 ranks the global `<configDir>/config.yaml` above the
        // project `.npmrc` (it's merged over the `.npmrc`-derived
        // config before the project workspace YAML). With no project
        // workspace YAML present, global config.yaml still beats
        // `.npmrc`.
        let project_npmrc = entries(&[("auto-install-peers", "true")]);
        let global_yaml = raw_yaml("autoInstallPeers: false\n");
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &project_npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: &global_yaml,
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            !resolved::auto_install_peers(&ctx),
            "global config.yaml=false should win over project npmrc=true"
        );
    }

    #[test]
    fn workspace_yaml_wins_over_global_config_yaml_by_default() {
        // pnpm v11: a project `pnpm-workspace.yaml` overrides the user's
        // global `config.yaml` (the workspace YAML is merged last).
        let global_yaml = raw_yaml("autoInstallPeers: true\n");
        let ws = raw_yaml("autoInstallPeers: false\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: &global_yaml,
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert!(
            !resolved::auto_install_peers(&ctx),
            "project workspace yaml=false should win over global config.yaml=true"
        );
    }

    #[test]
    fn env_alias_order_defines_priority() {
        let env = entries(&[
            ("CI", "true"),
            ("NPM_CONFIG_CI", "false"),
            ("npm_config_no_proxy", ".internal"),
        ]);
        assert_eq!(bool_from_env("ci", &env), Some(true));
        assert_eq!(
            string_from_env("noProxy", &env),
            Some(".internal".to_string())
        );
    }

    #[test]
    fn generated_enum_accessor_returns_typed_variant() {
        // `resolutionMode` is an enum-style union with a concrete
        // default. The generator should emit `resolved::ResolutionMode`
        // and a non-optional accessor instead of the old `Option<String>`.
        // Callers match on the variant rather than hand-parsing the raw
        // string.
        let npmrc = entries(&[("resolutionMode", "time-based")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(
            resolved::resolution_mode(&ctx),
            resolved::ResolutionMode::TimeBased
        );
    }

    #[test]
    fn generated_enum_accessor_uses_default_for_unknown_variant() {
        // An unrecognized value should not pollute the result — the
        // accessor falls back to the declared default when it has one.
        let npmrc = entries(&[("nodeLinker", "totally-fake")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::node_linker(&ctx), resolved::NodeLinker::Isolated);
    }

    #[test]
    fn generated_enum_accessor_preserves_strict_precedence_on_unknown_value() {
        // Regression: an unrecognized value in a higher-precedence
        // source must NOT fall through to a lower-precedence source.
        // The generator used to apply `from_str_normalized` per-source
        // via `.and_then`, which silently skipped the typo and let the
        // lower source win — a strict precedence violation.
        //
        // pnpm-workspace.yaml outranks the project `.npmrc` (pnpm
        // v10.5+/v11), so an unparseable value in the workspace YAML
        // must block the `.npmrc` value and fall back to the default.
        let npmrc = entries(&[("nodeLinker", "hoisted")]);
        let ws = raw_yaml("nodeLinker: totally-fake\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(
            resolved::node_linker(&ctx),
            resolved::NodeLinker::Isolated,
            "pnpm-workspace.yaml had a raw value, even if unparseable — \
             it must win over the project .npmrc and fall back to the \
             generated default"
        );
    }

    #[test]
    fn generated_enum_accessor_is_case_insensitive() {
        // pnpm normalizes enum values before matching; the generated
        // `from_str_normalized` mirrors that.
        let npmrc = entries(&[("nodeLinker", "Hoisted")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::node_linker(&ctx), resolved::NodeLinker::Hoisted);
    }

    #[test]
    fn generated_enum_accessor_reads_kebab_case_npmrc_alias() {
        // pnpm's `.npmrc` docs use `node-linker=hoisted` (kebab-case).
        // aube must accept it alongside the camelCase `nodeLinker` form —
        // otherwise the setting is silently ignored for anyone copying
        // from pnpm docs.
        let npmrc = entries(&[("node-linker", "hoisted")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::node_linker(&ctx), resolved::NodeLinker::Hoisted);
    }

    #[test]
    fn link_workspace_packages_accepts_deep_from_workspace_yaml() {
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws = raw_yaml("linkWorkspacePackages: deep\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(
            resolved::link_workspace_packages(&ctx),
            resolved::LinkWorkspacePackages::Deep
        );
    }

    #[test]
    fn link_workspace_packages_accepts_yaml_bool_values() {
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws = raw_yaml("linkWorkspacePackages: true\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(
            resolved::link_workspace_packages(&ctx),
            resolved::LinkWorkspacePackages::True
        );
    }

    #[test]
    fn link_workspace_packages_accepts_deep_from_npmrc() {
        let npmrc = entries(&[("link-workspace-packages", "deep")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(
            resolved::link_workspace_packages(&ctx),
            resolved::LinkWorkspacePackages::Deep
        );
    }

    #[test]
    fn npmrc_accepts_kebab_alias_for_camel_only_setting() {
        // `virtualStoreDirMaxLength` is declared in settings.toml
        // with the single npmrc key `virtualStoreDirMaxLength`. The
        // generator must auto-synthesize the kebab alias
        // `virtual-store-dir-max-length` so users copying from pnpm's
        // `.npmrc` docs get the expected behaviour.
        let npmrc = entries(&[("virtual-store-dir-max-length", "40")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::virtual_store_dir_max_length(&ctx), Some(40));
    }

    #[test]
    fn npmrc_accepts_camel_alias_for_kebab_only_setting() {
        // Mirror case: `prefer-frozen-lockfile` was declared only in
        // kebab form, so authors writing `preferFrozenLockfile` in
        // `.npmrc` (the pnpm-workspace.yaml spelling) were silently
        // ignored. Auto-synth fills in the camelCase alias too.
        let npmrc = entries(&[("preferFrozenLockfile", "false")]);
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::prefer_frozen_lockfile(&ctx), Some(false));
    }

    #[test]
    fn global_config_yaml_reads_string_setting() {
        // pnpm v11's global `config.yaml` is consulted through the same
        // `*_from_workspace_yaml` helpers (camelCase keys). A `storeDir`
        // set only in config.yaml must resolve when no higher source
        // speaks.
        let ws = BTreeMap::new();
        let cfg = raw_yaml("storeDir: /tmp/from-global-config\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: &cfg,
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::store_dir(&ctx),
            Some("/tmp/from-global-config".to_string())
        );
    }

    #[test]
    fn embedder_project_config_sits_below_cli_env_and_above_global_sources() {
        fn ctx<'a>(
            project: &'a [(String, String)],
            ws: &'a BTreeMap<String, yaml_serde::Value>,
            cfg: &'a BTreeMap<String, yaml_serde::Value>,
            env: &'a [(String, String)],
            cli: &'a [(String, String)],
        ) -> ResolveCtx<'a> {
            ResolveCtx {
                managed_aube_config: &[],
                project_aube_config: &[],
                project_npmrc: &[],
                project_config: project,
                user_aube_config: &[],
                user_npmrc: &[],
                workspace_yaml: ws,
                global_config_yaml: cfg,
                env,
                cli,
                embedder_defaults: &[],
            }
        }

        let ws = BTreeMap::new();
        let cfg = raw_yaml("storeDir: /tmp/from-global-config\n");
        let project = entries(&[("storeDir", "/tmp/from-project-config")]);
        let env = entries(&[("NPM_CONFIG_STORE_DIR", "/tmp/from-env")]);
        let cli = entries(&[("--store-dir", "/tmp/from-cli")]);

        assert_eq!(
            resolved::store_dir(&ctx(&project, &ws, &cfg, &[], &[])),
            Some("/tmp/from-project-config".to_string())
        );

        // The adjacent edge, and the one this test used to leave open by
        // passing an EMPTY workspace map: `projectConfig` is pushed ahead of
        // `workspaceYaml` in build.rs, and nothing failed if that order moved.
        // It is live under a pnpm incumbent, where a `pnpm-workspace.yaml` and
        // a `nub.jsonc` can both supply a value and the loser decides what
        // lands in the tree.
        let populated_ws = raw_yaml("storeDir: /tmp/from-workspace-yaml\n");
        assert_eq!(
            resolved::store_dir(&ctx(&project, &populated_ws, &cfg, &[], &[])),
            Some("/tmp/from-project-config".to_string()),
            "nub.jsonc outranks pnpm-workspace.yaml"
        );
        assert_eq!(
            resolved::store_dir(&ctx(&entries(&[]), &populated_ws, &cfg, &[], &[])),
            Some("/tmp/from-workspace-yaml".to_string()),
            "and the control: with no project config, the yaml is what wins"
        );
        assert_eq!(
            resolved::store_dir(&ctx(&project, &ws, &cfg, &env, &[])),
            Some("/tmp/from-env".to_string())
        );
        assert_eq!(
            resolved::store_dir(&ctx(&project, &ws, &cfg, &env, &cli)),
            Some("/tmp/from-cli".to_string())
        );
    }

    #[test]
    fn project_workspace_yaml_outranks_global_config_yaml() {
        // Precedence: the project-root `pnpm-workspace.yaml` overrides the
        // user's global `config.yaml` (matching pnpm v11, where the
        // project workspace manifest is applied after the global config).
        let ws = raw_yaml("storeDir: /tmp/from-project-ws\n");
        let cfg = raw_yaml("storeDir: /tmp/from-global-config\n");
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: &cfg,
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::store_dir(&ctx),
            Some("/tmp/from-project-ws".to_string()),
            "project pnpm-workspace.yaml must win over global config.yaml"
        );
    }

    #[test]
    fn global_config_yaml_outranks_user_npmrc() {
        // The global config.yaml ranks above user-scope sources: a value
        // in config.yaml beats the same key left in `~/.npmrc`.
        let user_npmrc = entries(&[("store-dir", "/tmp/from-user-npmrc")]);
        let cfg = raw_yaml("storeDir: /tmp/from-global-config\n");
        let ws = BTreeMap::new();
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &[],
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &user_npmrc,
            workspace_yaml: &ws,
            global_config_yaml: &cfg,
            env: &[],
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::store_dir(&ctx),
            Some("/tmp/from-global-config".to_string()),
            "global config.yaml must win over user .npmrc"
        );
    }

    #[test]
    fn a_blank_path_is_not_set_in_any_source() {
        let blank = entries(&[("modules-dir", " "), ("script-shell", "")]);
        let user = entries(&[("modules-dir", "deps")]);
        let ws = raw_yaml("modulesDir: ''\n");
        let env = entries(&[("npm_config_modules_dir", "")]);
        let ctx = |user_npmrc| ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &blank,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc,
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &env,
            cli: &blank,
            embedder_defaults: &[],
        };
        assert_eq!(resolved::modules_dir(&ctx(&[])), "node_modules");
        assert_eq!(resolved::modules_dir(&ctx(&user)), "deps");
        assert_eq!(resolved::script_shell(&ctx(&[])), None);
    }

    #[test]
    fn cache_dir_is_unset_until_configured() {
        // `cacheDir` deliberately carries no baked-in default so the
        // caller can tell "not configured" (fall back to the
        // XDG_CACHE_HOME-aware platform path, which appends `/aube`)
        // from "configured to a literal path". A default here would
        // have every install read `~/.cache/aube` and ignore
        // `XDG_CACHE_HOME`.
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::cache_dir(&ctx), None);
    }

    #[test]
    fn cache_dir_reads_aube_env_alias() {
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws: std::collections::BTreeMap<String, yaml_serde::Value> =
            std::collections::BTreeMap::new();
        let env = entries(&[("AUBE_CACHE_DIR", "/mnt/dev/cache/aube")]);
        let ctx = ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &ws,
            global_config_yaml: empty_yaml_map(),
            env: &env,
            cli: &[],
            embedder_defaults: &[],
        };
        assert_eq!(
            resolved::cache_dir(&ctx),
            Some("/mnt/dev/cache/aube".to_string())
        );
    }

    #[test]
    fn generated_string_accessor_reads_workspace_yaml() {
        // `storeDir` is a string setting with a workspaceYaml source.
        // Before the generator learned about `string_from_workspace_yaml`,
        // this returned `None` — the test guards the fix.
        let npmrc: Vec<(String, String)> = Vec::new();
        let ws = raw_yaml("storeDir: /tmp/from-ws\n");
        let ctx = ResolveCtx::files_only(&npmrc, &ws);
        assert_eq!(resolved::store_dir(&ctx), Some("/tmp/from-ws".to_string()));
    }
}
