//! Config-scoping policy — "mirror the active PM, never silently" (CP-3).
//!
//! Graph-shaping config fields (dependency pins via `overrides` /
//! `resolutions` / `pnpm.overrides`, catalogs, workspace membership) carry
//! different support across package managers. npm honors top-level
//! `overrides` but ignores `resolutions`; yarn is the mirror image; pnpm
//! through 10 honors `resolutions` and its own `pnpm.overrides` but ignores
//! top-level `overrides`, and from 11 reads its workspace file alone; bun
//! reads `resolutions` only where there is no `overrides`
//! ([`scope_bun_overrides`]). Applying *every* field universally —
//! which is what aube does by default — over-applies a pin where the
//! project's active PM would ignore it, and that breaks the lockfile
//! round-trip: `nub install` pins a dep the next `pnpm install` leaves
//! alone, so the two tools fight over the lockfile.
//!
//! The policy: nub applies exactly what the project's **active PM** would
//! apply, in that PM's dialect. When the active PM would *silently* ignore
//! a graph-shaping field the user wrote, nub applies nothing and emits one
//! dim warning so the ignore is never silent. The active PM is the [`Role`]
//! resolved from the `packageManager` declaration (preferred) or the
//! lockfile kind (fallback) — the same precedence identity resolution and
//! the lifecycle UA use.
//!
//! This module is pure policy: it gathers the manifest's override entries as
//! a neutral source-tagged list ([`gather_tagged_overrides`]), filters that
//! list down to the role-honored sources, folds the survivors back with the
//! native precedence ([`fold_tagged_overrides`]), and reports which fields it
//! dropped. The result is handed to the engine via the `EngineContext`
//! (`embedder_overrides`, `trusted_dependencies_honored`) — the engine's
//! `PackageJson::overrides_map` returns that scoped map verbatim. The tagging /
//! folding lives here in nub, not in aube: the upstream engine consumes only
//! the final map and assigns no policy to the sources, so the per-dialect
//! breakdown is nub's concern (it was previously exposed by aube-manifest's
//! `tagged_overrides` / `fold_tagged_overrides`, removed in the embedder
//! refactor when aube stopped needing it).

use aube_lockfile::LockfileKind;
use aube_manifest::PackageJson;
use aube_util::overrides::{OverrideMap, bun_selector};
use std::borrow::Cow;
use std::path::Path;

/// Which top-level / namespaced source a dependency-override entry came from.
/// Preserved un-merged so the per-dialect scoping policy can keep only the
/// active package manager's native field before folding back with precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverrideSource {
    /// yarn-style top-level `resolutions`.
    Resolutions,
    /// Namespaced `pnpm.overrides` (the only branded namespace nub scopes;
    /// nub's own config home is the manifest root, not an `aube`/`nub` object).
    NamespacedOverrides,
    /// Top-level `overrides` (npm / pnpm / bun).
    Overrides,
}

/// One override entry tagged with the manifest source it came from. `key` is
/// the raw selector string, `value` the raw version/spec string. No merge,
/// precedence, or `$name` resolution is applied.
#[derive(Debug, Clone)]
pub(crate) struct TaggedOverride {
    pub(crate) source: OverrideSource,
    pub(crate) key: String,
    pub(crate) value: String,
    /// Written in npm's nested form, `{"parent": {"child": "1"}}`.
    pub(crate) nested: bool,
}

/// Gather the manifest's override entries as a flat, source-tagged list — no
/// merge, no precedence, no `$name` resolution. Order within each source is
/// declaration order; order across sources is `resolutions`, then
/// `pnpm.overrides`, then top-level `overrides` (matching the engine's own
/// fold precedence).
/// Reads the manifest's raw `extra` map directly — the neutral seam the engine
/// used to expose as `PackageJson::tagged_overrides`.
pub(crate) fn gather_tagged_overrides(manifest: &PackageJson) -> Vec<TaggedOverride> {
    let mut out: Vec<TaggedOverride> = Vec::new();
    let push = |out: &mut Vec<TaggedOverride>,
                source: OverrideSource,
                obj: &serde_json::Map<String, serde_json::Value>| {
        for (key, value) in aube_manifest::flatten_overrides(obj) {
            out.push(TaggedOverride {
                source,
                nested: !obj.get(&key).is_some_and(serde_json::Value::is_string),
                key,
                value,
            });
        }
    };

    // yarn `resolutions` (lowest priority).
    if let Some(obj) = manifest
        .extra
        .get("resolutions")
        .and_then(|v| v.as_object())
    {
        push(&mut out, OverrideSource::Resolutions, obj);
    }
    // Branded `pnpm.overrides`. Gathered so the scoping policy can DROP it
    // under a non-pnpm role (brand-symmetry); under pnpm it's honored.
    if let Some(obj) = manifest
        .extra
        .get("pnpm")
        .and_then(|v| v.as_object())
        .and_then(|p| p.get("overrides"))
        .and_then(|v| v.as_object())
    {
        push(&mut out, OverrideSource::NamespacedOverrides, obj);
    }
    // Top-level `overrides` (npm / pnpm / bun) — highest priority.
    if let Some(obj) = manifest.extra.get("overrides").and_then(|v| v.as_object()) {
        push(&mut out, OverrideSource::Overrides, obj);
    }
    out
}

/// Fold a source-tagged list back into a precedence map: `resolutions`
/// (lowest), then `pnpm.overrides`, then top-level `overrides` (highest).
/// A stable sort by rank keeps within-source declaration order, then
/// later-wins on key collision reproduces a sequential per-source insert —
/// byte-identical to the engine's historical fold.
pub(crate) fn fold_tagged_overrides(tagged: Vec<TaggedOverride>) -> OverrideMap {
    let rank = |s: OverrideSource| match s {
        OverrideSource::Resolutions => 0u8,
        OverrideSource::NamespacedOverrides => 1,
        OverrideSource::Overrides => 2,
    };
    let mut tagged = tagged;
    tagged.sort_by_key(|t| rank(t.source));
    let mut out = OverrideMap::new();
    for t in tagged {
        out.insert(t.key, t.value);
    }
    out
}

/// The active package manager whose config dialect nub mirrors. Resolved
/// declaration-first (the `packageManager`/`devEngines` pin names the
/// owner) then lockfile-kind, exactly like identity resolution. `Nub` is
/// nub's own brand-symmetric identity: it honors un-branded cross-tool
/// fields only, never another PM's branded config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Nub,
}

impl Role {
    /// The user-facing name nub prints in a scoping warning ("this project
    /// uses {pm}").
    pub(crate) fn display(self) -> &'static str {
        match self {
            Role::Npm => "npm",
            Role::Pnpm => "pnpm",
            Role::Yarn => "yarn",
            Role::Bun => "bun",
            Role::Nub => "nub",
        }
    }
}

/// Resolve the active-PM [`Role`] from the declared `packageManager` name
/// (if it names a PM nub recognizes) then the detected lockfile kind. This
/// is the shared role mapping; the lifecycle UA composer
/// (`compose_lifecycle_ua`) routes through it so the two never diverge.
///
/// `declared` is the raw `(name, version)` from `packageManager` /
/// `devEngines`; `kind` is the resolved lockfile kind. An unknown declared
/// name (vlt, deno, …) falls through to the lockfile kind, mirroring
/// identity resolution. Returns `None` only when neither a recognized
/// declaration nor a lockfile kind is present (a truly fresh project) — the
/// caller treats that as "fresh = nub identity" for scoping purposes.
pub(crate) fn role_of(declared: Option<&str>, kind: Option<LockfileKind>) -> Option<Role> {
    if let Some(name) = declared {
        match name {
            "npm" => return Some(Role::Npm),
            "pnpm" => return Some(Role::Pnpm),
            "yarn" => return Some(Role::Yarn),
            "bun" => return Some(Role::Bun),
            "nub" => return Some(Role::Nub),
            // Unknown declared tool: fall through to the lockfile kind.
            _ => {}
        }
    }
    kind.map(|k| match k {
        LockfileKind::Pnpm => Role::Pnpm,
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => Role::Npm,
        LockfileKind::Yarn | LockfileKind::YarnBerry => Role::Yarn,
        LockfileKind::Bun => Role::Bun,
        // The generic nub.lock (aube's `Aube` slot under nub's filename
        // toggle) is nub identity.
        LockfileKind::Aube => Role::Nub,
    })
}

/// Does the active PM honor a top-level `overrides` block?
///
/// Matrix: npm@8.3+ and bun honor it; pnpm, yarn, and npm<8.3 ignore it.
/// nub identity honors it (un-branded cross-tool field). `major` is the
/// declared major version (`None` when undeclared — assume a modern,
/// honoring npm, since an undeclared lockfile-only npm project is almost
/// always a current npm).
fn honors_overrides(role: Role, major: Option<u64>, minor: Option<u64>) -> bool {
    match role {
        Role::Npm => match (major, minor) {
            // npm gained top-level `overrides` in 8.3.0.
            (Some(8), Some(m)) => m >= 3,
            (Some(maj), _) => maj >= 8,
            // Undeclared npm: assume modern (≥8.3).
            (None, _) => true,
        },
        Role::Bun => true,
        Role::Nub => true,
        Role::Pnpm | Role::Yarn => false,
    }
}

/// Does the active PM honor top-level yarn-style `resolutions`?
///
/// Matrix: pnpm 5 through 10, yarn (all), and bun honor it (bun unless there
/// is a top-level `overrides`, see [`scope_bun_overrides`]); npm (all) ignores
/// it. nub identity honors it. pnpm<5 predates `resolutions` support, and
/// pnpm 11 dropped it with its own `package.json` settings.
fn honors_resolutions(role: Role, major: Option<u64>) -> bool {
    match role {
        Role::Pnpm => major.is_none_or(|m| m >= 5) && reads_pnpm_manifest_settings(major),
        Role::Yarn => true,
        Role::Bun => true,
        Role::Nub => true,
        Role::Npm => false,
    }
}

/// Whether the package manager of `role` applies the `resolutions` of its project.
pub(crate) fn reads_resolutions(role: Role, major: Option<u64>, manifest: &PackageJson) -> bool {
    honors_resolutions(role, major)
        && (role != Role::Bun || bun_overrides_field(manifest) == "resolutions")
}

/// The field a new override goes in, one that [`scope_overrides`] keeps.
pub(crate) fn overrides_home(
    role: Role,
    manifest: Option<&PackageJson>,
) -> aube_util::OverridesHome {
    use aube_util::OverridesHome;
    match role {
        // With an `overrides` beside it, the project's `resolutions` would no longer apply.
        Role::Bun if manifest.is_some_and(|it| bun_overrides_field(it) == "resolutions") => {
            OverridesHome::Resolutions
        }
        Role::Npm | Role::Bun | Role::Nub => OverridesHome::Overrides,
        Role::Yarn => OverridesHome::Resolutions,
        Role::Pnpm => OverridesHome::PnpmSettings,
    }
}

/// Does the active PM honor the branded `pnpm.overrides` namespace? Only
/// pnpm itself — and crucially NOT nub identity, which is brand-symmetric:
/// nub never adopts another PM's branded config.
fn honors_namespaced_overrides(role: Role, major: Option<u64>) -> bool {
    role == Role::Pnpm && reads_pnpm_manifest_settings(major)
}

/// Does this major of pnpm read settings from `package.json`? pnpm 11 moved
/// the `pnpm` object and `resolutions` to `pnpm-workspace.yaml`. An undeclared
/// pnpm follows pnpm 10, as everywhere else.
pub(crate) fn reads_pnpm_manifest_settings(major: Option<u64>) -> bool {
    major.is_none_or(|m| m <= 10)
}

/// Does the active PM honor Bun's top-level `trustedDependencies` (the
/// build-script allowlist)? Only bun — at every major. Bun's current line
/// (1.3.x) still uses `trustedDependencies` for lifecycle-script approval
/// (bun.com/docs/install/lifecycle; bun source `install/lifecycle.zig` +
/// `lockfile.zig`), and ships no `onlyBuiltDependencies` / `approve-builds`
/// migration (zero hits in bun source). No version gate applies.
pub(crate) fn honors_trusted_dependencies(role: Role) -> bool {
    role == Role::Bun
}

const PNPM_11_OVERRIDES_FIX: &str = "move these pins to `overrides` in `pnpm-workspace.yaml`";

/// One graph-shaping field nub dropped because the active PM ignores it,
/// with the fix nub recommends. Rendered as a single dim warning line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IgnoredField {
    /// The manifest field name, as written (`overrides`, `resolutions`), or one
    /// entry of it (`overrides["foo"]`).
    pub(crate) field: Cow<'static, str>,
    /// The fix clause appended after the em-dash explanation.
    pub(crate) fix: String,
}

/// Scope a source-tagged override list to exactly the fields the active
/// `role` (at `major`/`minor`) honors, folding the survivors with aube's
/// native precedence. Returns the effective map and the list of
/// graph-shaping fields that were present in the manifest but ignored
/// under this role.
///
/// "Present but ignored" is per *source field*, not per entry: if a role
/// ignores top-level `overrides`, that's one warning regardless of how many
/// pins the block held. The fix clause names the role-native field the user
/// should move the pins to.
///
/// Precedence: the survivors keep the role-native ordering via
/// [`fold_tagged_overrides`]. For a single surviving source that's a straight
/// key→value map. Bun's fields go through [`scope_bun_overrides`] instead.
///
/// [`pnpm_manifest_settings_ignored`] reports `pnpm.overrides` under a pnpm that
/// no longer reads it, with the rest of its object.
pub(crate) fn scope_overrides(
    role: Role,
    major: Option<u64>,
    minor: Option<u64>,
    tagged: &[TaggedOverride],
) -> (OverrideMap, Vec<IgnoredField>) {
    let keep = |src: OverrideSource| match src {
        OverrideSource::Overrides => honors_overrides(role, major, minor),
        OverrideSource::Resolutions => honors_resolutions(role, major),
        OverrideSource::NamespacedOverrides => honors_namespaced_overrides(role, major),
    };

    // Only npm's `overrides` nests. pnpm fails on an object.
    let nests = |source| source == OverrideSource::Overrides;
    let kept: Vec<TaggedOverride> = tagged
        .iter()
        .filter(|t| keep(t.source) && (!t.nested || nests(t.source)))
        .cloned()
        .collect();
    let effective = fold_tagged_overrides(kept);

    // Which graph-shaping *fields* were present but dropped. Branded
    // `pnpm.overrides` under a non-pnpm role is the user's own pnpm-tutorial
    // residue, not a cross-tool pin to mirror — we never warn nub *into*
    // applying another PM's branded namespace, so it's excluded from the
    // warning surface (dropping it silently is correct: a non-pnpm PM
    // ignores it too).
    let present = |src: OverrideSource| tagged.iter().any(|t| t.source == src);
    let mut ignored = Vec::new();

    if present(OverrideSource::Overrides) && !honors_overrides(role, major, minor) {
        ignored.push(IgnoredField {
            field: "overrides".into(),
            // pnpm 10 and yarn both honor `resolutions`.
            fix: match role {
                Role::Pnpm if !reads_pnpm_manifest_settings(major) => PNPM_11_OVERRIDES_FIX,
                _ => "move these pins to `resolutions`",
            }
            .to_string(),
        });
    }
    if present(OverrideSource::Resolutions) && !honors_resolutions(role, major) {
        ignored.push(IgnoredField {
            field: "resolutions".into(),
            fix: match role {
                Role::Pnpm => PNPM_11_OVERRIDES_FIX,
                _ => "move these pins to `overrides`",
            }
            .to_string(),
        });
    }

    // Critical "not annoying" guard: suppress a warning when a HONORED
    // field already carries the same pin (a portable repo declaring the pin
    // in both `overrides` and `resolutions` for cross-PM compatibility must
    // stay SILENT — the ignore changes nothing). A field's warning is
    // suppressed when every pin it holds is already present, with the same
    // value, in the effective (honored) map.
    ignored.retain(|f| {
        let src = match f.field.as_ref() {
            "overrides" => OverrideSource::Overrides,
            "resolutions" => OverrideSource::Resolutions,
            _ => return true,
        };
        let entries: Vec<&TaggedOverride> = tagged.iter().filter(|t| t.source == src).collect();
        // Keep the warning only if at least one pin in the ignored field is
        // NOT already satisfied by the honored map.
        entries
            .iter()
            .any(|t| effective.get(&t.key) != Some(&t.value))
    });

    (effective, ignored)
}

/// Take out the `resolutions` that Yarn leaves out itself, so that Nub doesn't go by one
/// either, and say which those are.
pub(crate) fn drop_what_yarn_ignores(
    tagged: &mut Vec<TaggedOverride>,
    is_berry: bool,
) -> Vec<IgnoredField> {
    use aube_lockfile::yarn::{ResolutionReading, read_resolution};

    let mut ignored = Vec::new();
    tagged.retain(
        |TaggedOverride {
             source,
             key,
             value,
             nested,
         }| {
            if *source != OverrideSource::Resolutions
                || *nested
                || read_resolution(key, value, is_berry) != ResolutionReading::Ignored
            {
                return true;
            }
            if key.starts_with("//") {
                return false;
            }
            let is_read = |key: &str, value: &str| {
                read_resolution(key, value, is_berry) == ResolutionReading::Followed
            };
            let without_glob = key.trim_start_matches(['*', '/']);
            let fix = if without_glob != key && is_read(without_glob, value) {
                format!("use `{without_glob}` instead")
            } else if is_read(key, "*") {
                "use a version or range instead".to_string()
            } else {
                "use `name` or `parent/name`".to_string()
            };
            ignored.push(IgnoredField {
                field: format!("resolutions[{key:?}]").into(),
                fix,
            });
            false
        },
    );
    ignored
}

/// The one field Bun takes a project's overrides from.
fn bun_overrides_field(manifest: &PackageJson) -> &'static str {
    let has = |field: &str| manifest.extra.contains_key(field);
    if has("resolutions") && !has("overrides") {
        "resolutions"
    } else {
        "overrides"
    }
}

/// The rules in the field a project has for its overrides, as Bun reads them. A rule has several spellings (`{"a": {"b": "1"}}`, `a>b`, `a/b`), and each
/// comes out under one key (`a>b`), so that the resolver, the lockfile and the check
/// between the two see the same rule. `scoped` is [`super::bun_scopes_overrides`].
pub(crate) fn scope_bun_overrides(
    manifest: &PackageJson,
    scoped: bool,
) -> (OverrideMap, Vec<IgnoredField>) {
    let field = bun_overrides_field(manifest);
    let (rules, mut ignored) = bun_rules(manifest, field, scoped);
    let (resolutions, _) = bun_rules(manifest, "resolutions", scoped);
    if field == "overrides"
        && resolutions
            .iter()
            .any(|(key, spec)| rules.get(key) != Some(spec))
    {
        ignored.push(IgnoredField {
            field: "resolutions".into(),
            fix: "move these pins to `overrides`".to_string(),
        });
    }
    (rules, ignored)
}

fn bun_rules(
    manifest: &PackageJson,
    field: &str,
    scoped: bool,
) -> (OverrideMap, Vec<IgnoredField>) {
    use serde_json::Value;

    let resolutions = field == "resolutions";
    // Each row as its path in the manifest, its key, whether that is of a nested
    // rule, and its value.
    let mut rows = Vec::new();
    let declared = manifest.extra.get(field).and_then(Value::as_object);
    for (key, value) in declared.into_iter().flatten() {
        let path = format!("{field}[{key:?}]");
        match value {
            Value::Object(children) if !resolutions => {
                for (child, value) in children {
                    let path = format!("{path}[{child:?}]");
                    rows.push(match child.trim_start_matches("**/") {
                        "." => (path, key.clone(), false, value),
                        child if child.starts_with("//") => continue,
                        child => (path, format!("{key}>{child}"), true, value),
                    });
                }
            }
            _ => rows.push((path, key.clone(), false, value)),
        }
    }

    let mut rules = OverrideMap::new();
    let mut ignored = Vec::new();
    for (path, key, nested, value) in rows {
        let spec = value.as_str().unwrap_or_default();
        if key.starts_with("//") {
            // An older Bun records a comment in `overrides` like any other key.
            if !(scoped || nested || resolutions || spec.is_empty()) {
                rules.insert(key, spec.to_string());
            }
            continue;
        }
        let mut ignore = |fix: &str| {
            ignored.push(IgnoredField {
                field: path.clone().into(),
                fix: fix.to_string(),
            });
        };
        if spec.is_empty() || spec.starts_with("patch:") || scoped && spec == "-" {
            ignore("use a version or range instead");
            continue;
        }
        let key = match key.strip_prefix("**/") {
            Some(name) if resolutions && !scoped => name,
            _ => &key,
        };
        let key = match bun_selector(key) {
            Some((Some(parent), target)) if scoped => format!("{parent}>{target}"),
            Some((None, target)) if scoped || target.name == key => target.to_string(),
            read => {
                ignore(match read {
                    Some(_) => "scoped overrides require Bun 1.4 or later",
                    None => "use `name`, `name@range`, or `parent>name` (at most one parent)",
                });
                let parent = key.matches('/').count() > usize::from(key.starts_with('@'));
                if scoped || nested || resolutions && parent {
                    continue;
                }
                // An older Bun takes it for the name of a package and records it so.
                key.to_string()
            }
        };
        rules.insert(key, spec.to_string());
    }
    (rules, ignored)
}

/// The manifest's effective `packageExtensions`, scoped to the active `role`,
/// plus the top-level field to warn about when it's dropped.
///
/// Top-level `packageExtensions` is a nub-identity neutral field. pnpm reads
/// `pnpm.packageExtensions` / `pnpm-workspace.yaml` instead, and yarn reads
/// `.yarnrc.yml`. npm 12 and Bun 1.4.4 do read the top-level field, with rules of
/// their own and a record of what they did in the lockfile, so theirs go through
/// `EngineContext::manifest_extensions`. Here nub honors the top-level home ONLY
/// under its own identity;
/// under an npm/pnpm/yarn/bun compat role it applies exactly what the incumbent
/// would — pnpm's `pnpm.packageExtensions` under pnpm, nothing from the manifest
/// under npm/yarn/bun (yarn's own extensions ride the `.yarnrc.yml` config
/// cascade, not this manifest map). This is the packageExtensions arm of the
/// same "mirror the active PM, never silently" policy [`scope_overrides`]
/// implements for override fields.
///
/// The returned map is the manifest's sole packageExtensions contribution, fed
/// to the engine via `EngineContext::embedder_package_extensions`. The config
/// cascade (`.npmrc` / `pnpm-workspace.yaml` / `.yarnrc.yml`) is layered on top
/// by the engine and is unaffected — only the top-level manifest read leaks.
pub(crate) fn scope_package_extensions(
    role: Role,
    major: Option<u64>,
    manifest: &PackageJson,
) -> (
    serde_json::Map<String, serde_json::Value>,
    Option<IgnoredField>,
) {
    let object = |v: &serde_json::Value| v.as_object().cloned();
    let top_level = manifest.extra.get("packageExtensions").and_then(object);
    let pnpm_ns = manifest
        .extra
        .get("pnpm")
        .and_then(|p| p.get("packageExtensions"))
        .and_then(object);

    let keep = match role {
        // nub identity: the top-level home is nub's neutral surface.
        Role::Nub => top_level.clone(),
        // pnpm compat: mirror pnpm — its branded home, never the top-level one.
        Role::Pnpm => pnpm_ns.filter(|_| reads_pnpm_manifest_settings(major)),
        // yarn has no home in the manifest, npm's and bun's don't go through here.
        Role::Npm | Role::Yarn | Role::Bun => None,
    };
    let effective = keep.unwrap_or_default();

    // Warn iff a top-level block was present under a role that drops it AND the
    // drop actually changes the applied set — a portable repo mirroring the
    // same extensions into the kept home (pnpm's branded field) stays silent,
    // matching the "not annoying" guard in `scope_overrides`.
    let ignored = match (role, &top_level) {
        (Role::Nub, _) | (_, None) => None,
        (_, Some(obj)) => obj
            .iter()
            .any(|(k, v)| effective.get(k) != Some(v))
            .then(|| IgnoredField {
                field: "packageExtensions".into(),
                fix: package_extensions_fix(role, major),
            }),
    };

    (effective, ignored)
}

/// The settings in `package.json`'s `pnpm` object that pnpm 11 and later no
/// longer read, as one line naming the keys. The lists of approved and refused
/// builds are left out: the engine still takes those from here.
pub(crate) fn pnpm_manifest_settings_ignored(
    role: Role,
    major: Option<u64>,
    manifest: &PackageJson,
    workspace: &impl Fn(&str) -> Option<serde_json::Value>,
) -> Option<IgnoredField> {
    const KEYS: [&str; 15] = [
        "allowUnusedPatches",
        "allowedDeprecatedVersions",
        "audit",
        "auditConfig",
        "configDependencies",
        "executionEnv",
        "ignoredOptionalDependencies",
        "overrides",
        "packageExtensions",
        "patchedDependencies",
        "peerDependencyRules",
        "requiredScripts",
        "supportedArchitectures",
        "update",
        "updateConfig",
    ];
    if role != Role::Pnpm || reads_pnpm_manifest_settings(major) {
        return None;
    }
    let settings = manifest.extra.get("pnpm")?.as_object()?;
    let dead: Vec<String> = KEYS
        .into_iter()
        .filter(|key| {
            let value = settings.get(*key);
            value.is_some_and(|value| !is_covered(value, workspace(key).as_ref()))
        })
        .map(|key| format!("`{key}`"))
        .collect();
    (!dead.is_empty()).then(|| IgnoredField {
        field: "pnpm".into(),
        fix: format!("move {} to `pnpm-workspace.yaml`", dead.join(", ")),
    })
}

/// The settings in `pnpm-workspace.yaml` that the project's pnpm takes from another file,
/// unless that file has them.
pub(crate) fn pnpm_yaml_settings_ignored(root: &Path, manifest: &PackageJson) -> Vec<IgnoredField> {
    let Ok(Some(yaml)) = super::use_nub::read_workspace_yaml(root) else {
        return Vec::new();
    };
    let npmrc = aube_registry::config::load_npmrc_entries_split(root).project;
    let ignored = |key: &String| {
        let (major, minor, patch) = super::pnpm_settings::first_in_yaml(key);
        let newer = format!("pin pnpm {major}.{minor}.{patch} or later");
        let fix = if aube_util::PNPM_MANIFEST_SETTINGS.contains(&key.as_str()) {
            let given = manifest.gives_pnpm_setting(key);
            (!given).then(|| format!("move it to `pnpm.{key}` in `package.json`, or {newer}"))?
        } else {
            let mut settings = aube_settings::all();
            let meta = settings.find(|it| it.workspace_yaml_keys.contains(&key.as_str()))?;
            let names = |line: &str| {
                meta.npmrc_keys
                    .contains(&aube_settings::npmrc_base_key(line))
            };
            if npmrc.iter().any(|(line, _)| names(line)) {
                return None;
            }
            match meta.npmrc_keys.first() {
                // Nub reads the layout from `.npmrc` under every pnpm.
                Some(name) if meta.layout => format!("move it to `{name}` in `.npmrc`"),
                Some(name) => format!("move it to `{name}` in `.npmrc`, or {newer}"),
                None => newer,
            }
        };
        let field = format!("pnpm-workspace.yaml#{key}").into();
        Some(IgnoredField { field, fix })
    };
    let mut unread = yaml.keys().collect::<Vec<_>>();
    unread.retain(|key| !aube_manifest::workspace::yaml_setting_counts(key));
    unread.into_iter().filter_map(ignored).collect()
}

/// Drop the warning about a field whose every entry the project's
/// `pnpm-workspace.yaml` repeats: ignoring it changes nothing.
pub(crate) fn drop_fields_the_workspace_repeats(
    ignored: &mut Vec<IgnoredField>,
    manifest: &PackageJson,
    workspace: &impl Fn(&str) -> Option<serde_json::Value>,
) {
    ignored.retain(|ignored| {
        let key = match ignored.field.as_ref() {
            "resolutions" => "overrides",
            field => field,
        };
        let value = manifest.extra.get(ignored.field.as_ref());
        value.is_none_or(|value| !is_covered(value, workspace(key).as_ref()))
    });
}

/// Whether `other` holds everything `value` does.
fn is_covered(value: &serde_json::Value, other: Option<&serde_json::Value>) -> bool {
    use serde_json::Value;
    match value {
        Value::Object(entries) => entries
            .iter()
            .all(|(key, value)| is_covered(value, other.and_then(|other| other.get(key)))),
        Value::Array(items) => {
            let other = other.and_then(Value::as_array);
            items
                .iter()
                .all(|item| other.is_some_and(|other| other.contains(item)))
        }
        value => Some(value) == other,
    }
}

/// The fix clause for a dropped top-level `packageExtensions`, per active PM.
fn package_extensions_fix(role: Role, major: Option<u64>) -> String {
    match role {
        Role::Pnpm if !reads_pnpm_manifest_settings(major) => {
            "move it to `packageExtensions` in `pnpm-workspace.yaml`".to_string()
        }
        Role::Pnpm => "move it to `pnpm.packageExtensions`".to_string(),
        Role::Yarn => "move it to `.yarnrc.yml` `packageExtensions`".to_string(),
        Role::Npm => "npm 12 and later do".to_string(),
        Role::Bun => "Bun 1.4.4 and later do".to_string(),
        // Never dropped there.
        Role::Nub => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tag(source: OverrideSource, key: &str, value: &str) -> TaggedOverride {
        TaggedOverride {
            source,
            key: key.to_string(),
            value: value.to_string(),
            nested: false,
        }
    }

    #[test]
    fn role_of_prefers_declaration_then_lockfile_kind() {
        assert_eq!(
            role_of(Some("pnpm"), Some(LockfileKind::Npm)),
            Some(Role::Pnpm)
        );
        assert_eq!(
            role_of(Some("vlt"), Some(LockfileKind::Bun)),
            Some(Role::Bun)
        );
        assert_eq!(role_of(None, Some(LockfileKind::Aube)), Some(Role::Nub));
        assert_eq!(role_of(None, None), None);
    }

    #[test]
    fn nested_overrides_apply_only_where_npms_do() {
        let manifest: PackageJson = serde_json::from_str(
            r#"{
                "overrides": {"foo": {".": "1", "bar": "2"}, "bar": "3"},
                "pnpm": {"overrides": {"foo": {"bar": "2"}, "baz": "4"}}
            }"#,
        )
        .unwrap();
        let tagged = gather_tagged_overrides(&manifest);
        for (role, want) in [
            (Role::Npm, &["foo", "foo>**>bar", "bar"][..]),
            (Role::Nub, &["foo", "foo>**>bar", "bar"]),
            (Role::Pnpm, &["baz"]),
        ] {
            let (effective, _) = scope_overrides(role, None, None, &tagged);
            assert_eq!(effective.keys().collect::<Vec<_>>(), want, "{role:?}");
        }
    }

    #[test]
    fn a_resolution_that_yarn_leaves_out_is_named_and_dropped() {
        let (value, range) = ("use a version or range instead", "1.0.0");
        let any = "use `name` or `parent/name`";
        for (is_berry, key, target, fix) in [
            (false, "**/leaf", range, None),
            (false, "leaf", "npm:other@1.0.0", None),
            (false, "leaf", "latest", Some(value)),
            (false, "leaf/", range, Some(any)),
            (true, "a@1.0.0/@s/leaf@npm:^1.0.0", "latest", None),
            (true, "**/@s/leaf", range, Some("use `@s/leaf` instead")),
            (true, "a/**/leaf", range, Some(any)),
        ] {
            let mut tagged = vec![
                tag(OverrideSource::Resolutions, key, target),
                tag(OverrideSource::Resolutions, "//", "why"),
            ];
            let ignored = drop_what_yarn_ignores(&mut tagged, is_berry);
            let fixes: Vec<_> = ignored.iter().map(|it| it.fix.as_str()).collect();
            assert_eq!(fixes, Vec::from_iter(fix), "{key}: {target}");
            assert_eq!(tagged.len(), usize::from(fix.is_none()), "{key}: {target}");
        }
    }

    #[test]
    fn overrides_ignored_under_pnpm_is_warned_and_dropped() {
        let tagged = vec![tag(OverrideSource::Overrides, "lodash", "4.17.21")];
        let (eff, ignored) = scope_overrides(Role::Pnpm, Some(9), None, &tagged);
        assert!(eff.is_empty(), "pnpm must not apply top-level overrides");
        assert_eq!(ignored.len(), 1);
        assert_eq!(ignored[0].field, "overrides");
    }

    #[test]
    fn resolutions_ignored_under_npm_is_warned_and_dropped() {
        let tagged = vec![tag(OverrideSource::Resolutions, "lodash", "4.17.21")];
        let (eff, ignored) = scope_overrides(Role::Npm, Some(10), None, &tagged);
        assert!(eff.is_empty(), "npm must not apply resolutions");
        assert_eq!(ignored.len(), 1);
        assert_eq!(ignored[0].field, "resolutions");
    }

    /// Bun's reading of `fields` as `key: spec` lines, then the fields it skips.
    fn bun_reads(fields: serde_json::Value, scoped: bool) -> (Vec<String>, Vec<String>) {
        let manifest = manifest(&fields.to_string());
        let (rules, ignored) = scope_bun_overrides(&manifest, scoped);
        let rules = rules.iter().map(|(key, spec)| format!("{key}: {spec}"));
        let ignored = ignored.into_iter().map(|f| f.field.into_owned());
        (rules.collect(), ignored.collect())
    }

    #[test]
    fn bun_gives_every_spelling_of_a_rule_one_key() {
        let (rules, ignored) = bun_reads(
            json!({"overrides": {
                "//": "why",
                "flat": "1",
                "a": {".": "1", "child": "2", "ranged@npm:^3": "3"},
                "b@^2": {".": "4", "**/@s/child": "5"},
                "c>child": "6",
                "a>child": "7",
            }}),
            true,
        );
        let expected = [
            "flat: 1",
            "a: 1",
            "a>child: 7",
            "a>ranged@^3: 3",
            "b@^2: 4",
            "b@^2>@s/child: 5",
            "c>child: 6",
        ];
        assert_eq!(rules, expected);
        assert!(ignored.is_empty(), "{ignored:?}");

        let (rules, ignored) = bun_reads(
            json!({"resolutions": {"**/any": "1", "a/child": "2", "@s/a/**/child": "3"}}),
            true,
        );
        assert_eq!(rules, ["any: 1", "a>child: 2", "@s/a>child: 3"]);
        assert!(ignored.is_empty(), "{ignored:?}");
    }

    #[test]
    fn bun_names_each_override_it_skips() {
        let (rules, ignored) = bun_reads(
            json!({"overrides": {
                "a>b>c": "1",
                "a": {"b": {"c": "1"}, "b>c": "1"},
                "**/a": {"b": "1"},
                "removed": "-",
                "kept": "1",
            }}),
            true,
        );
        assert_eq!(rules, ["kept: 1"]);
        let expected = [
            r#"overrides["a>b>c"]"#,
            r#"overrides["a"]["b"]"#,
            r#"overrides["a"]["b>c"]"#,
            r#"overrides["**/a"]["b"]"#,
            r#"overrides["removed"]"#,
        ];
        assert_eq!(ignored, expected);

        let (rules, ignored) = bun_reads(json!({"resolutions": {"**/a>b": "1"}}), true);
        assert!(rules.is_empty(), "{rules:?}");
        assert_eq!(ignored, [r#"resolutions["**/a>b"]"#]);
    }

    #[test]
    fn bun_reads_resolutions_only_without_overrides() {
        let both = |pin: &str| json!({"overrides": {"a": "1"}, "resolutions": {"**/a": pin}});
        assert_eq!(bun_reads(both("1"), true), (vec!["a: 1".into()], vec![]));
        let warned = (vec!["a: 1".into()], vec!["resolutions".into()]);
        assert_eq!(bun_reads(both("2"), true), warned);
        let empty = json!({"overrides": {}, "resolutions": {"a": "1"}});
        let applies = |fields: &serde_json::Value| {
            reads_resolutions(Role::Bun, None, &manifest(&fields.to_string()))
        };
        assert!(!applies(&empty));
        assert!(applies(&json!({"resolutions": {"a": "1"}})));
        assert_eq!(bun_reads(empty, true), (vec![], vec!["resolutions".into()]));
    }

    #[test]
    fn bun_before_1_4_takes_a_key_for_a_name() {
        let (rules, ignored) = bun_reads(
            json!({"overrides": {
                "//": "why",
                "a": {".": "1", "b": "2"},
                "c@^1": "3",
                "d>e": "-",
            }}),
            false,
        );
        assert_eq!(rules, ["//: why", "a: 1", "c@^1: 3", "d>e: -"]);
        let expected = [
            r#"overrides["a"]["b"]"#,
            r#"overrides["c@^1"]"#,
            r#"overrides["d>e"]"#,
        ];
        assert_eq!(ignored, expected);

        let (rules, ignored) = bun_reads(
            json!({"resolutions": {"//": "why", "**/@s/a": "1", "b/c": "2", "d>e": "3"}}),
            false,
        );
        assert_eq!(rules, ["@s/a: 1", "d>e: 3"]);
        assert_eq!(ignored, [r#"resolutions["b/c"]"#, r#"resolutions["d>e"]"#]);
    }

    #[test]
    fn portable_repo_same_pins_stays_silent() {
        // A repo declaring the same pin in both fields for cross-PM
        // portability: under npm, `resolutions` is ignored — but `overrides`
        // carries the identical pin, so the ignore changes nothing. Silent.
        let tagged = vec![
            tag(OverrideSource::Overrides, "lodash", "4.17.21"),
            tag(OverrideSource::Resolutions, "lodash", "4.17.21"),
        ];
        let (eff, ignored) = scope_overrides(Role::Npm, Some(10), None, &tagged);
        assert_eq!(eff.get("lodash").unwrap(), "4.17.21");
        assert!(
            ignored.is_empty(),
            "honored field carries the same pin — must stay silent"
        );
    }

    #[test]
    fn portable_repo_divergent_pins_still_warns() {
        // Same field shape, but the pins DIFFER — the ignore now changes the
        // resolved version, so the warning must fire.
        let tagged = vec![
            tag(OverrideSource::Overrides, "lodash", "4.0.0"),
            tag(OverrideSource::Resolutions, "lodash", "5.0.0"),
        ];
        let (eff, ignored) = scope_overrides(Role::Npm, Some(10), None, &tagged);
        assert_eq!(eff.get("lodash").unwrap(), "4.0.0");
        assert_eq!(ignored.len(), 1, "divergent ignored pin must warn");
    }

    #[test]
    fn nub_identity_ignores_branded_pnpm_overrides() {
        // nub is brand-symmetric: it honors un-branded `overrides` /
        // `resolutions` but never another PM's branded `pnpm.overrides`.
        let tagged = vec![
            tag(OverrideSource::NamespacedOverrides, "lodash", "2.0.0"),
            tag(OverrideSource::Overrides, "left-pad", "1.3.0"),
        ];
        let (eff, ignored) = scope_overrides(Role::Nub, None, None, &tagged);
        assert_eq!(eff.get("left-pad").unwrap(), "1.3.0");
        assert!(
            !eff.contains_key("lodash"),
            "nub must not apply branded pnpm.overrides"
        );
        // Branded-namespace drops are silent (no cross-tool field to mirror).
        assert!(ignored.is_empty());
    }

    #[test]
    fn pnpm_honors_its_branded_overrides_and_resolutions() {
        let tagged = vec![
            tag(OverrideSource::Resolutions, "a", "1.0.0"),
            tag(OverrideSource::NamespacedOverrides, "b", "2.0.0"),
            tag(OverrideSource::Overrides, "c", "3.0.0"),
        ];
        let (eff, ignored) = scope_overrides(Role::Pnpm, Some(9), None, &tagged);
        assert_eq!(eff.get("a").unwrap(), "1.0.0");
        assert_eq!(eff.get("b").unwrap(), "2.0.0");
        assert!(!eff.contains_key("c"), "pnpm ignores top-level overrides");
        // Only the top-level `overrides` field is ignored → one warning.
        assert_eq!(ignored.len(), 1);
        assert_eq!(ignored[0].field, "overrides");
    }

    #[test]
    fn pnpm_11_reads_no_settings_from_package_json() {
        let json = r#"{
            "name": "app",
            "resolutions": {"a": "1.0.0"},
            "overrides": {"c": "3.0.0"},
            "pnpm": {
                "overrides": {"b": "2.0.0"},
                "packageExtensions": {"x": {"dependencies": {"y": "1"}}},
                "onlyBuiltDependencies": ["esbuild"],
                "supportedArchitectures": {"os": []}
            }
        }"#;
        let m = manifest(json);
        let tagged = gather_tagged_overrides(&m);
        let empty = |_: &str| None;
        for major in [Some(10), None] {
            let (eff, _) = scope_overrides(Role::Pnpm, major, None, &tagged);
            assert_eq!(eff.len(), 2, "pnpm {major:?}");
            let (extensions, _) = scope_package_extensions(Role::Pnpm, major, &m);
            assert_eq!(extensions.len(), 1, "pnpm {major:?}");
            assert_eq!(
                pnpm_manifest_settings_ignored(Role::Pnpm, major, &m, &empty),
                None
            );
        }

        let (eff, mut ignored) = scope_overrides(Role::Pnpm, Some(11), None, &tagged);
        assert!(eff.is_empty());
        let fields: Vec<_> = ignored.iter().map(|f| f.field.as_ref()).collect();
        assert_eq!(fields, ["overrides", "resolutions"]);
        assert!(
            ignored
                .iter()
                .all(|f| f.fix.contains("pnpm-workspace.yaml"))
        );
        assert!(
            scope_package_extensions(Role::Pnpm, Some(11), &m)
                .0
                .is_empty()
        );
        assert_eq!(
            pnpm_manifest_settings_ignored(Role::Pnpm, Some(11), &m, &empty)
                .unwrap()
                .fix,
            "move `overrides`, `packageExtensions` to `pnpm-workspace.yaml`"
        );

        // What the workspace file repeats changes nothing, so nothing is said.
        let repeated = |key: &str| {
            (key == "overrides")
                .then(|| serde_json::json!({"a": "1.0.0", "b": "2.0.0", "d": "4.0.0"}))
        };
        drop_fields_the_workspace_repeats(&mut ignored, &m, &repeated);
        assert_eq!(ignored.len(), 1);
        assert_eq!(ignored[0].field, "overrides");
        assert_eq!(
            pnpm_manifest_settings_ignored(Role::Pnpm, Some(12), &m, &repeated)
                .unwrap()
                .fix,
            "move `packageExtensions` to `pnpm-workspace.yaml`"
        );
    }

    #[test]
    fn npm_below_8_3_does_not_honor_overrides() {
        assert!(!honors_overrides(Role::Npm, Some(8), Some(2)));
        assert!(honors_overrides(Role::Npm, Some(8), Some(3)));
        assert!(honors_overrides(Role::Npm, Some(9), None));
        assert!(!honors_overrides(Role::Npm, Some(7), None));
    }

    #[test]
    fn only_bun_honors_trusted_dependencies() {
        // Bun honors `trustedDependencies` at every major (no version drop —
        // bun 1.3.x still uses it; see `honors_trusted_dependencies`).
        assert!(honors_trusted_dependencies(Role::Bun));
        assert!(!honors_trusted_dependencies(Role::Pnpm));
        assert!(!honors_trusted_dependencies(Role::Npm));
        assert!(!honors_trusted_dependencies(Role::Yarn));
        assert!(!honors_trusted_dependencies(Role::Nub));
    }

    fn manifest(json: &str) -> PackageJson {
        serde_json::from_str(json).expect("manifest parses")
    }

    #[test]
    fn nub_identity_honors_top_level_package_extensions() {
        let m = manifest(
            r#"{"name":"t","packageExtensions":{"foo@*":{"dependencies":{"bar":"1.0.0"}}}}"#,
        );
        let (eff, ignored) = scope_package_extensions(Role::Nub, None, &m);
        assert!(eff.contains_key("foo@*"), "nub honors the top-level home");
        assert!(ignored.is_none(), "nothing dropped under nub identity");
    }

    #[test]
    fn pnpm_role_drops_top_level_keeps_branded_and_warns() {
        let m = manifest(
            r#"{
                "name":"t",
                "packageExtensions":{"foo@*":{"dependencies":{"bar":"1.0.0"}}},
                "pnpm":{"packageExtensions":{"baz@*":{"peerDependencies":{"qux":"2.0.0"}}}}
            }"#,
        );
        let (eff, ignored) = scope_package_extensions(Role::Pnpm, None, &m);
        assert!(eff.contains_key("baz@*"), "pnpm keeps its branded home");
        assert!(!eff.contains_key("foo@*"), "pnpm drops the top-level home");
        let f = ignored.expect("dropped top-level warns");
        assert_eq!(f.field, "packageExtensions");
        assert!(f.fix.contains("pnpm.packageExtensions"));
    }

    #[test]
    fn npm_role_drops_top_level_with_warning() {
        let m = manifest(
            r#"{"name":"t","packageExtensions":{"foo@*":{"dependencies":{"bar":"1.0.0"}}}}"#,
        );
        let (eff, ignored) = scope_package_extensions(Role::Npm, None, &m);
        assert!(eff.is_empty(), "npm's own don't go through here");
        let f = ignored.expect("dropped top-level warns");
        assert_eq!(f.field, "packageExtensions");
        assert!(f.fix.contains("npm 12"), "an older npm has none");
    }

    #[test]
    fn portable_repo_mirrored_extensions_stays_silent_under_pnpm() {
        // The same extension declared in both top-level and pnpm.* for
        // cross-PM portability: pnpm applies the branded copy, so dropping the
        // top-level one changes nothing — no warning.
        let ext = r#"{"foo@*":{"dependencies":{"bar":"1.0.0"}}}"#;
        let m = manifest(&format!(
            r#"{{"name":"t","packageExtensions":{ext},"pnpm":{{"packageExtensions":{ext}}}}}"#
        ));
        let (eff, ignored) = scope_package_extensions(Role::Pnpm, None, &m);
        assert!(eff.contains_key("foo@*"));
        assert!(ignored.is_none(), "mirrored extension drop stays silent");
    }
}
