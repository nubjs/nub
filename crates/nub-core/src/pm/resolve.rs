//! The single PM pin reader. Every consumer that needs to know "which package
//! manager, which version" goes through here — there is no second pin parser.
//!
//! Resolution sources, in precedence order:
//!   1. `.yarnrc.yml`'s `yarnPath:` — a committed Berry release short-circuits
//!      everything (run that file directly; never download).
//!   2. `package.json#packageManager` — the Corepack standard.
//!   3. `package.json#devEngines.packageManager` (object form only).
//!
//! Unpinned (none of the above) is a valid state: [`resolve_target`] /
//! [`resolve_pin`] return `None`, and provisioning falls back to lockfile
//! inference elsewhere.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::Pm;
use crate::workspace::detect::{Project, detect_project};

/// A resolved PM pin: which manager, and the version spec if one was stated.
///
/// `version` is `None` when the manager is known but the version is not — e.g.
/// inferred from a lockfile rather than a `packageManager` field. There is no
/// `Exact`/`Inferred` enum; a present `String` is the literal spec (Corepack
/// hash suffix kept verbatim — see [`classify_yarn`] / [`parse_spec`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmPin {
    pub pm: Pm,
    pub version: Option<String>,
}

/// What provisioning should do with a resolved project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PmTarget {
    /// A committed Berry release at this path — exec it directly, never download.
    YarnPath(PathBuf),
    /// Provision (download/cache) the pinned manager, Berry included.
    Provision(PmPin),
}

/// WHICH field supplied the pin — the provenance `nub pm which` must report. The
/// resolution sources have a precedence order (yarnPath > packageManager >
/// devEngines), but the source they fire from is not recoverable from a [`PmPin`]
/// alone: a devEngines-only pin and a packageManager pin both produce the same
/// `PmPin`, so the CLI mislabels the former as "resolved from packageManager"
/// unless the resolver hands back the true source. This enum is that signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinSource {
    /// A committed Berry release named by `.yarnrc.yml`'s `yarnPath:`.
    YarnPath,
    /// The Corepack-standard `package.json#packageManager` field.
    PackageManager,
    /// The `package.json#devEngines.packageManager` fallback.
    DevEngines,
    /// The pnpm `pnpm-lock.yaml` records in `packageManagerDependencies`, inside
    /// a `devEngines.packageManager` range (see [`apply_pnpm_lockfile_pin`]).
    PnpmLockfile,
}

impl std::fmt::Display for PinSource {
    /// The exact provenance phrasing `nub pm which` prints after "resolved from ".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PinSource::YarnPath => ".yarnrc.yml yarnPath",
            PinSource::PackageManager => "packageManager",
            PinSource::DevEngines => "devEngines.packageManager",
            PinSource::PnpmLockfile => "pnpm-lock.yaml within devEngines.packageManager",
        })
    }
}

/// A resolved [`PmTarget`] with its provenance and any advisory warnings.
/// Warnings are structured (never printed here): the CLI owns all stderr output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmTargetResolution {
    pub target: PmTarget,
    pub source: PinSource,
    pub warnings: Vec<PinWarning>,
}

/// A resolved [`PmPin`] with its provenance and any advisory warnings — the
/// pin-level analogue of [`PmTargetResolution`], for `nub pm update`/`switch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmPinResolution {
    pub pin: PmPin,
    pub source: PinSource,
    pub warnings: Vec<PinWarning>,
}

/// A structured advisory the CLI prints to stderr (resolve.rs never writes to
/// stderr itself — output is the CLI's). Each variant carries the data its
/// [`Display`] renders, so the message text lives in one place and tests assert
/// on the variant, not on a formatted string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinWarning {
    /// A pin field is present but unusable (a yarn dist-tag such as
    /// `yarn@stable`; an unsupported manager; a missing version) — the project
    /// resolves as unpinned. `field` names where it came from, `spec` is the raw
    /// value, `reason` is the parser's message.
    Ignored {
        field: PinField,
        spec: String,
        reason: String,
    },
    /// `packageManager` and `devEngines.packageManager` both exist but disagree —
    /// either a different PM name, or a `packageManager` version the devEngines
    /// range does not admit. The legacy field is what nub executes, so it wins;
    /// the warning names the conflict.
    Disagreement {
        package_manager: String,
        dev_engines: String,
        kind: DisagreementKind,
    },
    /// `packageManager` names pnpm by a range or partial version (`pnpm@10`).
    /// nub resolves it to the newest matching release, as for npm and Yarn, but
    /// pnpm 10 and later ignore a non-exact `packageManager` (with a warning of
    /// their own), so the range belongs in `devEngines.packageManager`.
    RangeInPackageManager { spec: String },
}

/// Which pin field a [`PinWarning::Ignored`] refers to — drives the field name in
/// the message and keeps the two channels (legacy vs devEngines) distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinField {
    PackageManager,
    DevEngines,
}

impl std::fmt::Display for PinField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PinField::PackageManager => "packageManager",
            PinField::DevEngines => "devEngines.packageManager",
        })
    }
}

/// The two ways `packageManager` and `devEngines.packageManager` can disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisagreementKind {
    /// Different package managers named (`pnpm` vs `yarn`).
    Name,
    /// Same PM, but the `packageManager` exact version is outside the devEngines
    /// range (`pnpm@9.1.0` vs `devEngines …version: "^10"`).
    Version,
}

impl std::fmt::Display for PinWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PinWarning::Ignored {
                field,
                spec,
                reason,
            } => write!(f, "nub: ignoring {field} \"{spec}\": {reason}"),
            PinWarning::RangeInPackageManager { spec } => write!(
                f,
                "nub: packageManager \"{spec}\" is not an exact version, which pnpm 10 and \
                 later ignore — a range belongs in devEngines.packageManager"
            ),
            PinWarning::Disagreement {
                package_manager,
                dev_engines,
                kind,
            } => match kind {
                DisagreementKind::Name => write!(
                    f,
                    "nub: packageManager \"{package_manager}\" and devEngines.packageManager \
                     \"{dev_engines}\" name different package managers — running packageManager \
                     \"{package_manager}\""
                ),
                DisagreementKind::Version => write!(
                    f,
                    "nub: packageManager \"{package_manager}\" is outside the \
                     devEngines.packageManager range \"{dev_engines}\" — running packageManager \
                     \"{package_manager}\""
                ),
            },
        }
    }
}

/// Resolve what to run for the project at `cwd`. `None` means unpinned (no
/// `.yarnrc.yml yarnPath`, no `packageManager`, no `devEngines.packageManager`).
///
/// The provenance-free wrapper. New callers that need to report WHICH field
/// supplied the pin (`nub pm which`) should use [`resolve_target_with_source`].
pub fn resolve_target(cwd: &Path) -> Option<PmTarget> {
    resolve_target_with_source(cwd).map(|r| r.target)
}

/// [`resolve_target`] plus the provenance and any structured warnings the CLI
/// should surface. The provenance is what fixes the `nub pm which` mislabel: a
/// devEngines-only pin now reports `devEngines.packageManager`, not
/// `packageManager`. Warnings (present-but-unusable specs, packageManager ⇄
/// devEngines disagreement) are returned, never printed — the CLI owns stderr.
pub fn resolve_target_with_source(cwd: &Path) -> Option<PmTargetResolution> {
    // 1. A committed Berry release short-circuits everything — no pin field is
    //    read, so no field-level warnings can fire.
    if let Some(path) = committed_yarn_path(cwd) {
        return Some(PmTargetResolution {
            target: PmTarget::YarnPath(path),
            source: PinSource::YarnPath,
            warnings: Vec::new(),
        });
    }

    // 2. + 3. The pin from packageManager / devEngines.
    let manifest = root_manifest(cwd)?;
    let resolved = pin_from_manifest(&manifest);
    let Some((pin, source)) = resolved.pin else {
        // Unpinned, but a present-but-unusable field may still have warned; an
        // unpinned project surfaces nothing to run, so the warnings are dropped
        // here (resolve_pin_with_source is the channel that returns them).
        return None;
    };
    let (pin, source) = apply_pnpm_lockfile_pin(pin, source, &manifest, cwd);
    Some(PmTargetResolution {
        target: PmTarget::Provision(apply_yarnrc_signal(pin, cwd)),
        source,
        warnings: resolved.warnings,
    })
}

/// Resolve just the pin (for `nub pm which` / `nub pm update`). `None` means no
/// `packageManager` and no `devEngines.packageManager` field.
///
/// The pin is read from the workspace root, not just the nearest `package.json`:
/// a monorepo pins `packageManager` once at the root, and a member's `package.json`
/// rarely carries it. The *read* ([`declaration_dir`]) finds what
/// [`write_declared_pm`] *writes* ([`pin_target_dir`]): the two part only for a project
/// that its workspace doesn't list and that declares nothing itself.
///
/// A pin field that is PRESENT but unusable (`yarn@^4`, `bun@1.1.0`) resolves as
/// unpinned, but never silently: one warning lands on stderr naming the field, the
/// raw spec, and why it was ignored. pnpm warns here and corepack hard-errors;
/// saying nothing and falling through to a PATH PM would be the worst of the three.
pub fn resolve_pin(cwd: &Path) -> Option<PmPin> {
    resolve_pin_with_source(cwd).map(|r| r.pin)
}

/// [`resolve_pin`] plus provenance and the structured warnings — the channel that
/// returns the present-but-unusable and disagreement advisories for the CLI to
/// print. `None` means no usable pin (the same condition as [`resolve_pin`]);
/// warnings about an *ignored* field are lost on `None` because there is no
/// resolution to attach them to — they are advisory on a pin that *did* resolve.
pub fn resolve_pin_with_source(cwd: &Path) -> Option<PmPinResolution> {
    let manifest = root_manifest(cwd)?;
    let resolved = pin_from_manifest(&manifest);
    let (pin, source) = resolved.pin?;
    let (pin, source) = apply_pnpm_lockfile_pin(pin, source, &manifest, cwd);
    Some(PmPinResolution {
        pin: apply_yarnrc_signal(pin, cwd),
        source,
        warnings: resolved.warnings,
    })
}

/// Why a project whose pin field names npm, pnpm or Yarn still resolves as
/// unpinned: the [`PinWarning::Ignored`] for that field (`yarn@stable`, a
/// dist-tag with no major to classify by). `None` when the project resolves, carries no pin
/// field, or declares a manager nub doesn't provision (bun has its own message).
/// [`resolve_pin_with_source`] drops these warnings on `None`; callers that
/// report "unpinned" ask here first so the reason reaches the user.
pub fn unusable_pin(cwd: &Path) -> Option<PinWarning> {
    if committed_yarn_path(cwd).is_some() {
        return None;
    }
    let manifest = root_manifest(cwd)?;
    let resolved = pin_from_manifest(&manifest);
    if resolved.pin.is_some() {
        return None;
    }
    resolved.warnings.into_iter().find(|w| {
        matches!(w, PinWarning::Ignored { spec, .. }
            if matches!(spec.split('@').next(), Some("npm" | "pnpm" | "yarn")))
    })
}

/// A pnpm `devEngines.packageManager` range with no `packageManager` field runs
/// the pnpm `pnpm-lock.yaml` records in `packageManagerDependencies`, when the
/// range allows it, as pnpm itself does: pnpm 11.1.3 and later record the pnpm
/// they run there and keep that record while the range allows it. Without
/// this, every run would re-resolve the newest release in range, drifting from
/// the lockfile as new releases ship, and a cold download would find no
/// project-pinned digest for the version it fetched. A record the range does
/// not allow, or one below 11.1.3, leaves the range to resolve as before. So
/// does `onFail: "ignore"`, under which pnpm neither records nor follows the
/// pin and stays on the pnpm that launched it.
fn apply_pnpm_lockfile_pin(
    pin: PmPin,
    source: PinSource,
    manifest: &serde_json::Value,
    cwd: &Path,
) -> (PmPin, PinSource) {
    if source != PinSource::DevEngines || pin.pm != Pm::Pnpm || dev_engines_ignored(manifest) {
        return (pin, source);
    }
    let Some(range) = pin.version.as_deref() else {
        return (pin, source);
    };
    if semver::Version::parse(range).is_ok() {
        return (pin, source);
    }
    let recorded = crate::incumbent::pnpm_lockfile_version(&declaration_dir(cwd))
        .filter(|v| pnpm_records_own_pin(v) && pnpm_range_allows(range, v));
    match recorded {
        Some(version) => (
            PmPin {
                pm: Pm::Pnpm,
                version: Some(version),
            },
            PinSource::PnpmLockfile,
        ),
        None => (pin, source),
    }
}

/// Whether the manifest's `devEngines.packageManager` sets `onFail: "ignore"`.
fn dev_engines_ignored(manifest: &serde_json::Value) -> bool {
    manifest
        .get("devEngines")
        .and_then(|d| d.get("packageManager"))
        .and_then(|p| p.get("onFail"))
        .and_then(|f| f.as_str())
        == Some("ignore")
}

/// Whether the workspace-root `devEngines.packageManager` sets
/// `onFail: "ignore"`: pnpm then keeps no record of the pin in
/// `pnpm-lock.yaml`, so `nub pm update` keeps the hashed `packageManager`.
pub fn pnpm_pin_ignored(cwd: &Path) -> bool {
    root_manifest(cwd).is_some_and(|m| dev_engines_ignored(&m))
}

/// Whether `range` admits `version`, read with npm's grammar as pnpm reads it
/// and as provisioning resolves the range against the registry.
fn pnpm_range_allows(range: &str, version: &str) -> bool {
    match (
        crate::tool_range::ToolRange::parse(range),
        semver::Version::parse(version),
    ) {
        (Some(range), Ok(version)) => range.matches(&version),
        _ => false,
    }
}

/// A version-less yarn pin (a name-only `devEngines` entry, a URL
/// `packageManager`) can't split classic from Berry by major, so a
/// `.yarnrc.yml` beside the pin decides it, as [`project_pm_identity`] does.
/// [`pin_from_manifest`] sees only the manifest, so the file check lives here.
fn apply_yarnrc_signal(pin: PmPin, cwd: &Path) -> PmPin {
    let yarnrc_present = || declaration_dir(cwd).join(".yarnrc.yml").is_file();
    match pin {
        PmPin {
            pm: Pm::Yarn,
            version: None,
        } if yarnrc_present() => PmPin {
            pm: classify_yarn(None, true),
            version: None,
        },
        pin => pin,
    }
}

/// The pure core of [`resolve_pin`]: the pin (with its source) from an
/// already-parsed manifest, plus the structured warnings — a present-but-unusable
/// field, and a `packageManager` ⇄ `devEngines` disagreement when both are
/// present. Absent fields are silent (`pin: None`, no warnings).
struct ManifestPin {
    /// The resolved pin and which field supplied it, or `None` when unpinned.
    pin: Option<(PmPin, PinSource)>,
    warnings: Vec<PinWarning>,
}

fn pin_from_manifest(manifest: &serde_json::Value) -> ManifestPin {
    // `packageManager` wins; `devEngines.packageManager` (object form) is the
    // fallback. Both are parsed by the same spec parser. An unusable
    // `packageManager` does NOT fall through to devEngines — the project stated a
    // pin nub can't honor, so it runs unpinned (with the warning), never on a
    // half-matching secondary field.
    if let Some(spec) = manifest.get("packageManager").and_then(|v| v.as_str()) {
        return match parse_spec(spec) {
            Ok(pin) => {
                // Both fields present + agreeing → silent; disagreeing → warn,
                // packageManager (the field nub executes) wins.
                let mut warnings = Vec::new();
                if pnpm_ignores_range(&pin) {
                    warnings.push(PinWarning::RangeInPackageManager {
                        spec: spec.to_string(),
                    });
                }
                if let Some(w) = disagreement_warning(spec, &pin, manifest) {
                    warnings.push(w);
                }
                ManifestPin {
                    pin: Some((pin, PinSource::PackageManager)),
                    warnings,
                }
            }
            Err(err) => ManifestPin {
                pin: None,
                warnings: vec![PinWarning::Ignored {
                    field: PinField::PackageManager,
                    spec: spec.to_string(),
                    reason: err.to_string(),
                }],
            },
        };
    }
    // devEngines carries name + version as separate keys; feed them straight to
    // the shared classifier. A name with no version is valid here (version stays
    // `None`), so unlike `packageManager` there's no required-version check.
    let Some(dev) = manifest
        .get("devEngines")
        .and_then(|d| d.get("packageManager"))
    else {
        return ManifestPin {
            pin: None,
            warnings: Vec::new(),
        };
    };
    let Some(name) = dev.get("name").and_then(|v| v.as_str()) else {
        return ManifestPin {
            pin: None,
            warnings: Vec::new(),
        };
    };
    let version = dev.get("version").and_then(|v| v.as_str());
    match classify(name, version) {
        Ok(pin) => ManifestPin {
            pin: Some((pin, PinSource::DevEngines)),
            warnings: Vec::new(),
        },
        Err(err) => {
            let spec = match version {
                Some(v) => format!("{name}@{v}"),
                None => name.to_string(),
            };
            ManifestPin {
                pin: None,
                warnings: vec![PinWarning::Ignored {
                    field: PinField::DevEngines,
                    spec,
                    reason: err.to_string(),
                }],
            }
        }
    }
}

/// When a `packageManager` pin resolves AND a `devEngines.packageManager` exists,
/// flag a disagreement: a different PM name, or a `packageManager` exact version
/// the devEngines range does not admit. Returns `None` when they agree, when
/// devEngines is absent/malformed, or when its version can't be range-checked (a
/// name-only devEngines entry constrains only the name). The legacy
/// `packageManager` is what nub runs, so it always "wins"; this only warns.
fn disagreement_warning(
    pm_spec: &str,
    pm_pin: &PmPin,
    manifest: &serde_json::Value,
) -> Option<PinWarning> {
    let dev = manifest
        .get("devEngines")
        .and_then(|d| d.get("packageManager"))?;
    // An array lists acceptable managers in any order: the pin agrees when ANY
    // entry naming its manager accepts it, so the verdict never depends on order.
    let pm_name = pm_pin.pm.to_string();
    let named: Vec<(&str, Option<&str>)> = match dev {
        serde_json::Value::Array(items) => items.iter().filter_map(dev_engines_entry).collect(),
        other => dev_engines_entry(other).into_iter().collect(),
    };
    let spec = |(name, version): (&str, Option<&str>)| match version {
        Some(v) => format!("{name}@{v}"),
        None => name.to_string(),
    };
    let same_pm: Vec<_> = named
        .iter()
        .copied()
        .filter(|(n, _)| *n == pm_name)
        .collect();

    // Name mismatch: yarn classic vs Berry both print `yarn`, so compare on the
    // Display name (the user-visible PM), not the classic/Berry split.
    if same_pm.is_empty() {
        return Some(PinWarning::Disagreement {
            package_manager: pm_spec.trim().to_string(),
            dev_engines: spec(*named.last()?),
            kind: DisagreementKind::Name,
        });
    }

    // Same PM: does packageManager's exact version satisfy a devEngines range?
    // Strip the Corepack hash suffix before parsing (it rides as semver build
    // metadata and isn't part of the comparison). An entry with no version, or a
    // range that can't parse, isn't a checkable disagreement, so it accepts
    // rather than warning on noise; so does a pin version that can't parse.
    let pm_version = pm_pin.version.as_deref()?;
    let pm_bare = pm_version.split('+').next().unwrap_or(pm_version);
    let parsed = semver::Version::parse(pm_bare).ok()?;
    let accepts = |(_, version): &(&str, Option<&str>)| {
        version.is_none_or(|range| {
            crate::tool_range::ToolRange::parse(range).is_none_or(|req| req.matches(&parsed))
        })
    };
    if same_pm.iter().any(accepts) {
        return None;
    }
    Some(PinWarning::Disagreement {
        package_manager: pm_spec.trim().to_string(),
        dev_engines: same_pm.into_iter().map(spec).collect::<Vec<_>>().join(", "),
        kind: DisagreementKind::Version,
    })
}

/// The project's PM identity at the NAME level — the declared-first identity
/// probe (`identity-policy` (no such document), Axiom 1: declaration outranks
/// lockfile inference). Unlike [`resolve_pin`] it never reads a project as
/// unpinned just because the pin's *version* is unusable, and it sees identity
/// channels that carry no provisionable version:
///
///   - a committed `yarnPath` with no `packageManager` field at all → yarn Berry;
///   - a present-but-unusable spec (`yarn@^4`) → still names yarn;
///   - an out-of-scope manager (`bun@1.1.0`) → still names bun (the guard
///     refuses a cross-PM pin even toward a PM nub doesn't provision).
///
/// `berry` is true when the yarn identity is Berry (committed yarnPath, pinned
/// major >= 2, or a versionless yarn beside a `.yarnrc.yml`). Read-only and
/// silent — the guard is a probe, not a resolution, so no warnings print here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PmIdentity {
    pub name: String,
    pub berry: bool,
}

/// The raw `(name, version)` the project's pin fields declare at the workspace
/// root — no usability filtering, no name allowlist, and the Corepack
/// `+sha512` suffix stripped from the version. The role-first UA's input: the
/// lifecycle UA impersonates the *declared* identity (and its pinned version)
/// even when the pin is unusable for provisioning, so this reader sees what
/// [`resolve_pin`] would warn about and ignore.
pub fn declared_pm_raw(cwd: &Path) -> Option<(String, Option<String>)> {
    let manifest = root_manifest(cwd)?;
    let (name, version) = raw_pin_name_version(&manifest)?;
    let version = version.map(|v| {
        v.split_once('+')
            .map_or(v.as_str(), |(bare, _)| bare)
            .to_string()
    });
    Some((name, version))
}

/// The workspace-root `packageManager` field's `(name, version)` — the exact
/// Corepack ENFORCEMENT field ONLY, with the `+sha512` build metadata stripped.
/// Deliberately does NOT fall back to `devEngines.packageManager` the way
/// [`declared_pm_raw`] does: `packageManager` is the exact pin a tool executes,
/// while `devEngines` is a range-of-intent. The nub self-shim reads through this
/// so a `devEngines.packageManager` naming nub (a range) never drives a provision
/// or a spurious not-exact notice — only the exact `packageManager` field does.
/// `None` when there is no `packageManager` field at the workspace root.
pub fn declared_package_manager_field(cwd: &Path) -> Option<(String, Option<String>)> {
    let manifest = root_manifest(cwd)?;
    let spec = manifest
        .get("packageManager")
        .and_then(|v| v.as_str())?
        .trim();
    let (name, version) = match spec.split_once('@') {
        Some((n, v)) => (n, Some(v.to_string())),
        None => (spec, None),
    };
    if name.is_empty() {
        return None;
    }
    let version = version.map(|v| {
        v.split_once('+')
            .map_or(v.as_str(), |(bare, _)| bare)
            .to_string()
    });
    Some((name.to_string(), version))
}

/// The workspace-root `packageManager` field decomposed as
/// `(name, exact_version, sha512_hex)` — but ONLY when it pins an EXACT semver
/// WITH a `+sha512.<hex>` suffix (`pnpm@9.1.0+sha512.abc…`). Returns `None` for
/// every weaker shape: no `packageManager` field, a devEngines-only pin, a
/// range/dist-tag version, or an exact version with no hash. This is the
/// warm-exact-re-pin reader — `nub pm use <pm>@<exact>` consults it to decide
/// whether the pin hash it would otherwise recompute already lives on disk
/// (only the `packageManager` field is read; devEngines is a range expression of
/// intent, never an exact+hash pin nub could trust without re-fetching).
pub fn declared_package_manager_exact_hash(cwd: &Path) -> Option<(String, String, String)> {
    let manifest = root_manifest(cwd)?;
    let spec = manifest
        .get("packageManager")
        .and_then(|v| v.as_str())?
        .trim();
    let (name, version_with_suffix) = spec.split_once('@')?;
    if name.is_empty() {
        return None;
    }
    let (version, suffix) = version_with_suffix.split_once('+')?;
    // The suffix must be exactly `sha512.<hex>` — the shape write_declared_pm
    // commits. Anything else (a build-metadata tag, a different algo) is not a
    // pin hash nub can reuse.
    let hex = suffix.strip_prefix("sha512.")?;
    if hex.is_empty() {
        return None;
    }
    // The version must be a concrete X.Y.Z — a range/dist-tag never reaches the
    // packageManager field in nub's own writes, but a hand-edited manifest could
    // carry one, and those MUST still resolve+fetch.
    semver::Version::parse(version).ok()?;
    Some((name.to_string(), version.to_string(), hex.to_string()))
}

pub fn project_pm_identity(cwd: &Path) -> Option<PmIdentity> {
    if committed_yarn_path(cwd).is_some() {
        return Some(PmIdentity {
            name: "yarn".to_string(),
            berry: true,
        });
    }
    let manifest = root_manifest(cwd)?;
    let (name, version) = raw_pin_name_version(&manifest)?;
    let berry = name == "yarn" && {
        let yarnrc_present = declaration_dir(cwd).join(".yarnrc.yml").is_file();
        classify_yarn(version.as_deref(), yarnrc_present) == Pm::YarnBerry
    };
    Some(PmIdentity { name, berry })
}

/// The raw `(name, version)` a manifest's pin fields state, with NO usability
/// check — `packageManager` first, then `devEngines.packageManager` (object or
/// array). An array naming more than one distinct tool says any of them is
/// acceptable, so it is no single pin and yields `None`, leaving the lockfile to
/// decide; an array repeating one tool yields that tool, with a version only when
/// every entry states the same one. That is `aube_lockfile::declared_package_manager`'s
/// rule, which the engine and the CLI's config surface use, so the role read here
/// never depends on the array's order. The identity probe's reader;
/// [`pin_from_manifest`] stays the strict, warning-emitting one.
fn raw_pin_name_version(manifest: &serde_json::Value) -> Option<(String, Option<String>)> {
    if let Some(spec) = manifest.get("packageManager").and_then(|v| v.as_str()) {
        let spec = spec.trim();
        let (name, version) = match spec.split_once('@') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (spec, None),
        };
        return (!name.is_empty()).then(|| (name.to_string(), version));
    }
    let dev = manifest.get("devEngines")?.get("packageManager")?;
    let entries: Vec<(&str, Option<&str>)> = match dev {
        serde_json::Value::Array(items) => items.iter().filter_map(dev_engines_entry).collect(),
        other => dev_engines_entry(other).into_iter().collect(),
    };
    let (name, version) = *entries.first()?;
    if entries.iter().any(|(n, _)| *n != name) {
        return None;
    }
    let version = entries
        .iter()
        .all(|(_, v)| *v == version)
        .then_some(version)
        .flatten();
    Some((name.to_string(), version.map(str::to_string)))
}

/// The version the workspace-root manifest declares for `tool`, `+sha512`
/// suffix stripped. A single pin ([`declared_pm_raw`]) answers only for the tool
/// it names. A `devEngines.packageManager` array of several tools is no single
/// pin, so the lockfile picks the tool, and the entries naming that tool give
/// its version when they all state the same one: `[pnpm@^11, npm@^11]` beside
/// `pnpm-lock.yaml` is pnpm 11 in either order. Mirrors
/// `aube_lockfile::declared_version_for`.
pub fn declared_pm_version(cwd: &Path, tool: &str) -> Option<String> {
    let manifest = root_manifest(cwd)?;
    let version = raw_version_for(&manifest, tool)?;
    Some(
        version
            .split_once('+')
            .map_or(version.as_str(), |(bare, _)| bare)
            .to_string(),
    )
}

fn raw_version_for(manifest: &serde_json::Value, tool: &str) -> Option<String> {
    if let Some((name, version)) = raw_pin_name_version(manifest) {
        return (name == tool).then_some(version).flatten();
    }
    if manifest.get("packageManager").is_some() {
        return None;
    }
    let items = manifest
        .get("devEngines")?
        .get("packageManager")?
        .as_array()?;
    let versions: Vec<Option<&str>> = items
        .iter()
        .filter_map(dev_engines_entry)
        .filter(|(name, _)| *name == tool)
        .map(|(_, version)| version)
        .collect();
    let first = *versions.first()?;
    versions
        .iter()
        .all(|v| *v == first)
        .then_some(first)
        .flatten()
        .map(str::to_string)
}

/// A `devEngines.packageManager` entry's `(name, version)`, when it names a tool.
fn dev_engines_entry(entry: &serde_json::Value) -> Option<(&str, Option<&str>)> {
    let name = entry.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| (name, entry.get("version").and_then(|v| v.as_str())))
}

/// Per-process, mtime-validated cache of the root manifest keyed by the
/// resolved manifest FILE path. `declared_pm_raw` is called several times per PM
/// command (config-scoping, the lifecycle UA, the install-signals re-read) and
/// each call walked + read + parsed the same `package.json`; this collapses
/// those to one read per `(path, mtime)`. mtime validation makes it stale-proof:
/// any rewrite of the manifest (the in-process engine mid-command) bumps the
/// mtime, the next lookup misses, and the file is re-read.
static ROOT_MANIFEST_CACHE: crate::config_cache::MtimeCache<serde_json::Value> =
    crate::config_cache::MtimeCache::new();

/// The `package.json` value at [`declaration_dir`].
pub fn root_manifest(cwd: &Path) -> Option<std::sync::Arc<serde_json::Value>> {
    let project = detect_project(cwd)?;
    manifest_at(&declaring_dir(&project), &project)
}

/// `dir`'s `package.json`, read through [`ROOT_MANIFEST_CACHE`] so repeated callers
/// within one command share a single read + parse. Returns an `Arc` so a cache hit is
/// a pointer clone, not a deep manifest copy.
fn manifest_at(dir: &Path, project: &Project) -> Option<std::sync::Arc<serde_json::Value>> {
    let path = dir.join("package.json");
    ROOT_MANIFEST_CACHE.get_or_read(&path, || {
        // `detect_project` already parsed this one.
        if dir == project.root {
            return Some(project.manifest.clone());
        }
        crate::package_json::load(&path).ok()
    })
}

/// The result of [`write_declared_pm`]: the manifest written, and the
/// `devEngines.packageManager` range written beside the pin (the caller's
/// summary line echoes it; `None` when the caller asked for the pin-only
/// write — `nub pm update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredPmWrite {
    path: PathBuf,
    pub dev_engines_range: Option<String>,
    /// Whether `packageManager` carries the `+sha512.<hex>` suffix — every pin
    /// but pnpm 11+, whose hash lives in `pnpm-lock.yaml` instead.
    pub pin_hashed: bool,
    /// The tarball's sha512, hex — on the pin when `pin_hashed`, and the digest
    /// the caller checks `pnpm-lock.yaml` against when not.
    pub sha512_hex: String,
}

/// Put the `+sha512.<hex>` hash back on an unhashed pnpm 11+ pin, for when
/// `pnpm-lock.yaml` does not yet record the verified digest (no lockfile, a
/// sync that failed, or a pnpm that never records it): a cold download on a
/// fresh checkout then still has a project-pinned digest to check. The hash
/// goes where the pinned pnpm accepts it without a warning: on
/// `packageManager` alone below 11.8, on both fields from 11.8 (see
/// [`pnpm_compares_pin_hashes`]). Once the lockfile records the same digest,
/// `nub pm use` writes the pair hashless again.
pub fn hash_package_manager_pin(
    cwd: &Path,
    name: &str,
    version: &str,
    sha512_hex: &str,
) -> Result<()> {
    let hashed = format!("{version}+sha512.{sha512_hex}");
    let both = pnpm_compares_pin_hashes(version);
    edit_manifest(cwd, |obj| {
        obj.insert(
            "packageManager".to_string(),
            serde_json::Value::String(format!("{name}@{hashed}")),
        );
        if !both {
            return;
        }
        let entries = match obj
            .get_mut("devEngines")
            .and_then(|d| d.get_mut("packageManager"))
        {
            Some(serde_json::Value::Array(items)) => items.iter_mut().collect::<Vec<_>>(),
            Some(entry) => vec![entry],
            None => Vec::new(),
        };
        for entry in entries {
            let ours = entry.get("name").and_then(|n| n.as_str()) == Some(name)
                && entry.get("version").and_then(|v| v.as_str()) == Some(version);
            if ours {
                entry["version"] = serde_json::Value::String(hashed.clone());
            }
        }
    })?;
    Ok(())
}

/// Write the `packageManager` declaration into the workspace-root
/// `package.json` — the identity-setting write behind `nub pm use` (and the
/// version bump behind `nub pm update`). Per the PM identity policy
/// (`identity-policy` (no such document), Axiom 3) this is the ONLY code path
/// that writes the field:
///
///   - `packageManager: "<name>@<exact>+sha512.<hex>"` — the resolved record
///     corepack / yarn-classic-1.22.21+ / turbo execute. The field is
///     exact-only across the ecosystem, so `version` must be the
///     already-resolved exact version, and `sha512_hex` the hex digest of the
///     verified tarball (computed by the caller — pin-implies-fetch: you can't
///     write an honest hash without the bytes).
///   - when `maintain_dev_engines` is true (`nub pm use` — the
///     identity-setting verb), `devEngines.packageManager` is written
///     alongside — `{ "name": "<name>", "version": "^<exact>", "onFail":
///     "warn" }` (for pnpm 11+ both fields hold the bare exact version
///     instead; see [`dev_engines_mirrors_pin`]), replacing the prior object-form value (array form is
///     spliced — see below) while `devEngines` siblings
///     (`runtime`/`os`/`cpu`/`libc`) survive.
///     Not duplication (the 2026-06-10 ruling that killed never-create):
///     devEngines is the range + policy npm/pnpm enforce natively (no
///     corepack needed; survives corepack death), `packageManager` the exact
///     pin for the corepack/turbo dialect — `use` maintains both together so
///     they cannot drift. `onFail: "warn"` is load-bearing: npm 11 enforces
///     devEngines (EBADDEVENGINES), so a bare `{name}` entry hard-breaks
///     every `npx`/`npm` invocation in the repo for teammates — found live
///     by the conformance harness's round-trip leg.
///   - when false (`nub pm update`), the field is untouched: the existing
///     devEngines range is the USER'S constraint that update floats within —
///     rewriting it to the caret of the new exact would silently narrow
///     their stated intent.
///
/// `name` is a string (not [`Pm`]) because `use bun` declares a manager nub
/// doesn't provision. Existing `devEngines` siblings (`os`/`cpu`/`libc`/
/// `runtime`) and all other manifest content survive; an ARRAY-form
/// `devEngines.packageManager` is spliced (the entry naming this PM replaced
/// in place, else appended), never clobbered wholesale — the spec allows the
/// array and the user's other declared managers are their data, not ours.
/// Indentation, line endings, and the trailing newline are reproduced (see
/// [`edit_manifest`]). Errors if no `package.json` exists at the target dir —
/// Nub never creates one (no silent scaffolding).
pub fn write_declared_pm(
    name: &str,
    version: &str,
    sha512_hex: &str,
    cwd: &Path,
    maintain_dev_engines: bool,
) -> Result<DeclaredPmWrite> {
    // Fail closed on a non-exact version: writing `packageManager: "pnpm@^9"`
    // breaks corepack (hard error), pnpm (warn + drop), and yarn classic 1.22.21+
    // (startup exit 1) — the caller resolves ranges/tags BEFORE writing. A '+' is
    // rejected too: the hash suffix is appended here, never passed in.
    if version.contains('+') || semver::Version::parse(version).is_err() {
        bail!(
            "write_declared_pm needs an exact resolved version (e.g. 9.1.0), got \"{version}\" — \
             ranges/tags are resolved before the declaration is written"
        );
    }

    // Only a pair nub writes in full mirrors: with devEngines left alone (a
    // hand-written range `update` floats within), the hash stays on the pin.
    let mirrors = maintain_dev_engines && dev_engines_mirrors_pin(name, version);
    let range = maintain_dev_engines.then(|| {
        if mirrors {
            version.to_string()
        } else {
            format!("^{version}")
        }
    });
    let pin = if mirrors {
        format!("{name}@{version}")
    } else {
        format!("{name}@{version}+sha512.{sha512_hex}")
    };
    let path = edit_manifest(cwd, |obj| {
        obj.insert("packageManager".to_string(), serde_json::Value::String(pin));
        let Some(range) = &range else { return };
        let entry = serde_json::json!({ "name": name, "version": range, "onFail": "warn" });
        let dev = obj
            .entry("devEngines".to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !dev.is_object() {
            // A malformed (non-object) devEngines can't carry the pin; replace it.
            *dev = serde_json::Value::Object(serde_json::Map::new());
        }
        let dev = dev
            .as_object_mut()
            .expect("devEngines is an object per the guard above");
        match dev.get_mut("packageManager") {
            // The spec's ARRAY form: splice the entry naming this PM in place
            // (its array position and the other declared managers survive), else
            // append — never clobber a user's multi-manager declaration with the
            // object form.
            Some(serde_json::Value::Array(items)) => {
                match items
                    .iter_mut()
                    .find(|e| e.get("name").and_then(|n| n.as_str()) == Some(name))
                {
                    Some(slot) => *slot = entry,
                    None => items.push(entry),
                }
            }
            _ => {
                dev.insert("packageManager".to_string(), entry);
            }
        }
    })?;
    Ok(DeclaredPmWrite {
        path,
        dev_engines_range: range,
        pin_hashed: !mirrors,
        sha512_hex: sha512_hex.to_string(),
    })
}

/// pnpm 11 prints a warning on every command when `packageManager` and
/// `devEngines.packageManager` disagree. Up to 11.5 it compares the pin's version
/// (hash stripped) with the devEngines version as written; from 11.8 it also
/// compares hashes, and a hash on one side only warns. The one pair both accept is
/// the one pnpm's own `pnpm init` and `self-update` write: the same exact version
/// in both fields and no hash, which pnpm records in `pnpm-lock.yaml` instead. So
/// for pnpm 11 and later nub writes that pair; every other manager keeps the
/// `+sha512` pin and the `^<exact>` range.
fn dev_engines_mirrors_pin(name: &str, version: &str) -> bool {
    name == "pnpm" && semver::Version::parse(version).is_ok_and(|v| v.major >= 11)
}

/// Whether pnpm `version` compares the hashes on `packageManager` and
/// `devEngines.packageManager`: from 11.8 a hash on one field alone warns on
/// every command and the same hash on both does not; 11.0 to 11.7 warn on a
/// hash in `devEngines` and accept one on `packageManager` alone. pnpm 12
/// accepts either. Measured with real pnpm 11.0.0 to 11.29.0 and 12.23.0.
pub fn pnpm_compares_pin_hashes(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|v| v >= semver::Version::new(11, 8, 0))
}

/// Whether pnpm `version`, pinned by `devEngines.packageManager`, records its
/// own integrity in `pnpm-lock.yaml`'s `packageManagerDependencies` on its
/// first command, creating the lockfile when there is none. 11.1.3 is the
/// first release that does; 11.0.0 to 11.1.2 leave the pin out of the
/// lockfile (measured against every minor from 11.0 to 11.29, and 12.23).
pub fn pnpm_records_own_pin(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|v| v >= semver::Version::new(11, 1, 3))
}

/// Drop `packageManager` from the workspace-root manifest, for a pnpm 11.1.3+
/// project pinned by a `devEngines.packageManager` range: pnpm warns on every
/// command when the two fields hold different versions, and the version a
/// range resolves to lives in `pnpm-lock.yaml` instead.
pub fn remove_package_manager_pin(cwd: &Path) -> Result<()> {
    edit_manifest(cwd, |obj| {
        obj.shift_remove("packageManager");
    })?;
    Ok(())
}

/// Whether `packageManager: pnpm@<v>` and a `devEngines.packageManager.version`
/// form the pnpm 11+ pair [`write_declared_pm`] writes (and `pnpm init` writes):
/// the same exact version in both, hash ignored. `nub pm update` floats such a
/// pair within the pin's major and rewrites both, as `pnpm self-update` does,
/// rather than reading the exact version as a range that admits nothing newer.
/// Any other exact devEngines version is the user's constraint and stays put.
pub fn is_pnpm_11_pair(name: &str, dev_engines_version: &str, pin_version: &str) -> bool {
    let bare = |v: &str| v.split_once('+').map_or(v, |(b, _)| b).trim().to_string();
    let dev = bare(dev_engines_version);
    dev_engines_mirrors_pin(name, &dev) && dev == bare(pin_version)
}

/// Whether a `devEngines.packageManager.version` is exactly the shape nub
/// itself writes — `^<exact>` (a caret over a full semver, e.g. `^9.1.0`,
/// [`write_declared_pm`]'s form). Anything else (`>=9 <10`, `~9.2`, even a
/// partial `^9`) is a hand-written range: `nub pm update` re-derives a
/// nub-shaped range from the new exact but preserves a hand-written one
/// verbatim (`maintain_dev_engines = false`).
pub fn nub_shaped_range(range: &str) -> bool {
    range
        .strip_prefix('^')
        .is_some_and(|v| semver::Version::parse(v).is_ok())
}

/// Whether `nub pm update` rewrites `devEngines.packageManager` along with the
/// pin, given its `range` and the `packageManager` version beside it (`None`
/// when that field is absent). Only the pairs Nub itself writes move with the
/// pin: a pnpm 11+ exact pair, or `^x.y.z` beside `packageManager` x.y.z with
/// the `onFail: "warn"` Nub writes. Any other range is the user's and is kept:
/// a bare `^x.y.z` with no `packageManager` (what `pnpm init` writes), or a
/// caret under another `onFail` beside the hashed pin an earlier update left
/// as its fallback. No range at all gets one.
pub fn update_rewrites_dev_engines(
    name: &str,
    range: Option<&str>,
    package_manager_version: Option<&str>,
    on_fail: Option<&str>,
) -> bool {
    let Some(range) = range else {
        return true;
    };
    let Some(pin) = package_manager_version else {
        return false;
    };
    let bare = pin.split_once('+').map_or(pin, |(b, _)| b).trim();
    is_pnpm_11_pair(name, range, pin)
        || (nub_shaped_range(range)
            && range.strip_prefix('^') == Some(bare)
            && on_fail == Some("warn"))
}

/// The workspace-root `devEngines.packageManager.onFail`, when set.
pub fn dev_engines_on_fail(cwd: &Path) -> Option<String> {
    root_manifest(cwd)?
        .get("devEngines")?
        .get("packageManager")?
        .get("onFail")?
        .as_str()
        .map(str::to_string)
}

/// Detected surface formatting of a manifest: the per-level indent unit (taken
/// from the first indented line — tabs vs N spaces), the line ending (CRLF vs
/// LF), and whether the file ends with a newline. A single-line / unindented file
/// gets the 2-space default; a file with no newline at all is treated as LF.
struct ManifestFormat {
    indent: String,
    /// `true` when the file uses Windows `\r\n` line endings — reproduced on
    /// write so a pin edit never silently converts a CRLF manifest to LF (which
    /// reads as a whole-file diff in git).
    crlf: bool,
    trailing_newline: bool,
}

fn detect_format(content: &str) -> ManifestFormat {
    // `\r\n` if any CRLF appears: serde emits `\n`-joined output, so we
    // post-process to `\r\n` only when the source was CRLF. A lone `\r` (old-Mac)
    // isn't a case real package.json files hit; treat it as LF.
    let crlf = content.contains("\r\n");
    // `.lines()` strips both `\n` and a trailing `\r`, so indent detection is
    // line-ending-agnostic.
    let indent = content
        .lines()
        .find_map(|line| {
            let ws_len = line.len() - line.trim_start_matches([' ', '\t']).len();
            (ws_len > 0 && !line.trim().is_empty()).then(|| line[..ws_len].to_string())
        })
        .unwrap_or_else(|| "  ".to_string());
    ManifestFormat {
        indent,
        crlf,
        // A CRLF file's terminator is `\r\n`; either ending counts as "ends with
        // a newline" for the trailing-newline state.
        trailing_newline: content.ends_with('\n'),
    }
}

/// Read → edit → atomically rewrite the `package.json` at [`pin_target_dir`] (the
/// same workspace-root rule [`crate::version_management`]'s pin uses). The shared
/// body of every pin writer:
///
///   - **Formatting-preserving** (the Volta steal): the file's detected indent
///     unit, line ending (CRLF vs LF), and trailing-newline presence are
///     reproduced, and `serde_json`'s `preserve_order` keeps the user's key
///     order — a pin write must not reformat the manifest.
///   - **Atomic, crash-safe rewrite**: write a sibling temp file then `rename`
///     over the target. A `package.json` carries the user's whole manifest, so a
///     torn write (crash / full disk mid-`write`) must never leave it truncated —
///     the original survives until the rename, and the rename is atomic on the
///     same filesystem.
///   - Errors if no `package.json` exists at the target dir — Nub never creates
///     one (no silent scaffolding).
fn edit_manifest(
    cwd: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<PathBuf> {
    let dir = pin_target_dir(cwd);
    if !dir.join("package.json").is_file() {
        bail!(
            "no package.json at {} to write packageManager into",
            dir.display()
        );
    }
    edit_manifest_at(&dir, edit)
}

/// [`edit_manifest`] for the `package.json` in `dir` itself.
pub(crate) fn edit_manifest_at(
    dir: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<PathBuf> {
    let path = dir.join("package.json");

    let content =
        crate::package_json::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let format = detect_format(&content);
    let mut manifest: serde_json::Value = crate::package_json::parse(&content)
        .with_context(|| format!("parsing {}", path.display()))?;

    let obj = manifest
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?;
    edit(obj);

    let serialized = serialize_manifest(&manifest, &format)
        .with_context(|| format!("serializing {}", path.display()))?;

    // A symlinked manifest (one package.json shared by several checkouts) is
    // edited at its target: renaming over the link itself would replace it with
    // a private copy and leave the shared file unchanged.
    let target =
        std::fs::canonicalize(&path).with_context(|| format!("resolving {}", path.display()))?;
    let target_dir = target.parent().unwrap_or(dir);
    let tmp = target_dir.join(format!(".package.json.nub-{}.tmp", crate::rand_suffix()));
    std::fs::write(&tmp, &serialized).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", target.display()));
    }

    Ok(path)
}

/// Public face of [`edit_manifest`] for the CLI's `pm use nub` / `use pnpm`
/// migration edits (the one verb sanctioned to restructure identity-bearing
/// manifest fields). Same contract: format-preserving, atomic, never
/// scaffolds a missing `package.json`.
pub fn edit_root_manifest(
    cwd: &Path,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<PathBuf> {
    edit_manifest(cwd, edit)
}

/// Pretty-print with the detected indent unit (vs `to_string_pretty`'s hardwired
/// two spaces) and reproduce the line ending (CRLF vs LF) and trailing-newline
/// state. serde's pretty formatter always emits `\n`; a CRLF source has every
/// `\n` rewritten to `\r\n` after serialization so the diff stays the two pin
/// keys, never a line-ending flip across the whole file.
fn serialize_manifest(manifest: &serde_json::Value, format: &ManifestFormat) -> Result<String> {
    use serde::Serialize;
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(format.indent.as_bytes());
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    manifest.serialize(&mut ser).context("serializing JSON")?;
    let mut out = String::from_utf8(buf).context("serialized JSON is not UTF-8")?;
    if format.crlf {
        // The serialized body has no `\r` of its own (serde emits `\n`), so a
        // plain replace is exact and idempotent.
        out = out.replace('\n', "\r\n");
    }
    if format.trailing_newline {
        out.push_str(if format.crlf { "\r\n" } else { "\n" });
    }
    Ok(out)
}

/// Resolve where a pin is written: the project a package-manager command at `cwd` acts
/// on (the workspace root if one lists the project there, else that project), else
/// `cwd`.
pub fn pin_target_dir(cwd: &Path) -> PathBuf {
    detect_project(cwd).map_or_else(|| cwd.to_path_buf(), |project| acted_on(&project))
}

/// Where the package manager of the project at `cwd` is declared. It is
/// [`pin_target_dir`], unless that is a project which its workspace doesn't list and
/// which declares none itself: then the workspace's declaration still holds there.
pub fn declaration_dir(cwd: &Path) -> PathBuf {
    detect_project(cwd).map_or_else(|| cwd.to_path_buf(), |project| declaring_dir(&project))
}

fn acted_on(project: &Project) -> PathBuf {
    match &project.workspace_root {
        Some(workspace) if *workspace != project.root => {
            crate::incumbent::install_root(&project.root).unwrap_or_else(|| workspace.clone())
        }
        _ => project.root.clone(),
    }
}

fn declaring_dir(project: &Project) -> PathBuf {
    let dir = acted_on(project);
    let declares = || {
        yarn_path_in(&dir).is_some()
            || manifest_at(&dir, project).is_some_and(|manifest| {
                manifest.get("packageManager").is_some()
                    || manifest.pointer("/devEngines/packageManager").is_some()
            })
    };
    let around = match &project.workspace_root {
        Some(workspace) if *workspace == dir && !declares() => {
            crate::incumbent::pnpm_workspace_around(&dir)
        }
        Some(workspace) if dir.starts_with(workspace) && !declares() => Some(workspace.clone()),
        _ => None,
    };
    around.unwrap_or(dir)
}

/// Parse a `packageManager`-style spec (`name@version`). The `version` is
/// mandatory in this strict form (Corepack requires it); a value with no `@`
/// errors naming the required `name@version` shape. The Corepack hash suffix
/// (`yarn@4.2.2+sha512.xxxx`) is kept verbatim in `version` — resolution never
/// lies about what was written; the engine strips it before download.
fn parse_spec(spec: &str) -> Result<PmPin> {
    let spec = spec.trim();
    let (name, version) = spec.split_once('@').with_context(|| {
        format!("packageManager \"{spec}\" must be in name@version form (e.g. pnpm@9.1.0)")
    })?;
    // A URL/git reference in place of a version (`pnpm@https://…`, `pnpm@git+…`)
    // is a Corepack-supported form meaning "fetch this artifact" — there is no
    // semver to pin. nub can't provision an arbitrary tarball as a PM version,
    // so it treats the field as NAME-only (no version pin) and falls through to
    // the user's PM on PATH / a dynamic default — matching pnpm, which does not
    // version-switch on a URL spec. Without this the URL reached the semver
    // resolver and aborted the run (`unexpected character 'h'`).
    if is_url_version_ref(version) {
        return classify(name, None);
    }
    classify(name, Some(version))
}

/// Whether a `packageManager` *version* slot holds a URL / git / file reference
/// rather than a semver-ish spec — `https://…`, `git+…`, `git://…`, a `git@…`
/// shorthand, or a `file:…` path Corepack accepts. Such a value carries no
/// version to pin (see [`parse_spec`]). A bare `host:path` SSH shorthand is left
/// out deliberately: it is ambiguous against a real version and not worth the
/// false-positive risk.
fn is_url_version_ref(version: &str) -> bool {
    let v = version.trim();
    v.contains("://") || v.starts_with("git+") || v.starts_with("git@") || v.starts_with("file:")
}

/// Whether pnpm itself would drop this `packageManager` pin: pnpm 10 and later
/// ignore a non-exact version there, while pnpm 9, npm and Yarn read one. Judged
/// by the range's lower-bound major, the line `pnpm@10` or `pnpm@^10.2` resolves
/// to; a version with no major (`pnpm@latest`) resolves past 10.
fn pnpm_ignores_range(pin: &PmPin) -> bool {
    let (Pm::Pnpm, Some(v)) = (pin.pm, pin.version.as_deref()) else {
        return false;
    };
    semver::Version::parse(v.trim()).is_err() && yarn_range_major(v).is_none_or(|m| m >= 10)
}

/// Map a `(name, version)` pair to a [`PmPin`], applying the yarn classic/berry
/// split. The version (with any hash suffix) is stored verbatim.
fn classify(name: &str, version: Option<&str>) -> Result<PmPin> {
    let pm = match name {
        "npm" => Pm::Npm,
        "pnpm" => Pm::Pnpm,
        "yarn" => {
            // A *pinned* yarn (version present) must classify by major to pick
            // the `yarn` vs `@yarnpkg/cli-dist` package. An exact version or a
            // range (`yarn@^4`, in either field, as for pnpm and npm) carries one;
            // a dist-tag (`yarn@stable`, `yarn@berry`) can't be split, so it is
            // rejected naming the requirement rather than silently provisioning
            // classic for a Berry tag. A genuinely absent version (the
            // lockfile-inference seam) still flows through the yarnrc signal in
            // `classify_yarn`.
            if let Some(v) = version {
                if yarn_range_major(v).is_none() {
                    bail!(
                        "yarn \"{v}\" needs a numeric version or range (e.g. 4.2.2, ^4) — \
                         dist-tags (stable, berry) can't tell classic yarn from Berry"
                    );
                }
            }
            classify_yarn(version, false)
        }
        other => bail!("unsupported package manager \"{other}\" — nub manages npm, pnpm, and yarn"),
    };
    Ok(PmPin {
        pm,
        version: version.map(str::to_string),
    })
}

/// The single yarn classic-vs-Berry classifier:
///   - pinned: a `version` is present → major `>= 2` is Berry.
///   - no usable version → fall back to the `.yarnrc.yml` presence signal
///     (`yarnrc_present`): a sibling means Berry, otherwise classic.
///
/// The pinned route ([`classify`]) calls this with the version. The unpinned route
/// does NOT reach here — it defers to whatever `yarn` is on PATH, or to the
/// lockfile's format. [`project_pm_identity`] and [`apply_yarnrc_signal`] call
/// the `None`-version arm: a versionless yarn declaration beside a
/// `.yarnrc.yml` is Berry.
fn classify_yarn(version: Option<&str>, yarnrc_present: bool) -> Pm {
    match version.and_then(yarn_range_major) {
        Some(major) if major >= 2 => Pm::YarnBerry,
        Some(_) => Pm::Yarn,
        // No usable version: fall back to the .yarnrc.yml signal.
        None if yarnrc_present => Pm::YarnBerry,
        None => Pm::Yarn,
    }
}

/// Extract the major version from a yarn spec, tolerating the Corepack hash
/// suffix (`4.2.2+sha512.…`) and partial versions (`4`, `4.2`). The major is the
/// leading run of digits before the first `.`, `+`, or `-`.
fn yarn_major(version: &str) -> Option<u32> {
    let leading: String = version.chars().take_while(|c| c.is_ascii_digit()).collect();
    leading.parse().ok()
}

/// [`yarn_major`] for a range's lower bound: `^4.5.0`, `~4.2`, `>=2 <5` and
/// `v4` all lead with the major once the operator is stripped. An upper-bound-
/// only range (`<5`) or a wildcard has no major and stays `None`. The CLI's
/// classic-vs-Berry gate for `nub pm use yarn@<spec>` too.
pub fn yarn_range_major(version: &str) -> Option<u32> {
    yarn_major(version.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '^' | '~' | '>' | '=' | 'v')
    }))
}

/// Read the single `yarnPath:` key from `.yarnrc.yml` at the project root,
/// resolved relative to that root. A committed Berry release lives there
/// (`.yarn/releases/yarn-4.2.2.cjs`).
///
/// Public so the CLI's Berry-pin refusal can tell "commit a release" apart from
/// "you already committed one" (the message must not instruct the user to do
/// what they already did).
///
/// This is a hand line-scan for one flat top-level `yarnPath:` key, because
/// nub-core takes no YAML dependency. LIMITATION: only a single, top-level, unindented `yarnPath:`
/// entry is recognized; a nested or multi-document form is not (no real-world
/// `.yarnrc.yml` nests `yarnPath`).
pub fn committed_yarn_path(cwd: &Path) -> Option<PathBuf> {
    // A Berry monorepo commits `.yarnrc.yml` (and the release it points at) at the
    // workspace root, not in each member, so resolve at the workspace root — the
    // same dir [`resolve_pin`] reads the pin from.
    yarn_path_in(&declaration_dir(cwd))
}

/// The `yarnPath` of `root`'s own `.yarnrc.yml`, which it is relative to.
fn yarn_path_in(root: &Path) -> Option<PathBuf> {
    let content = std::fs::read_to_string(root.join(".yarnrc.yml")).ok()?;
    for line in content.lines() {
        // Top-level keys are unindented; a leading space means nested config.
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("yarnPath:") {
            let value = strip_yaml_value(rest);
            if !value.is_empty() {
                return Some(root.join(value));
            }
        }
    }
    None
}

/// Extract a scalar YAML value from the text after a `key:`. A quoted value is
/// taken verbatim (quotes stripped); an unquoted value has a trailing inline
/// `# comment` removed — `yarnPath: .yarn/releases/x.cjs # pinned` is the path,
/// not `… # pinned`. Comments are only recognized on unquoted values (a `#`
/// inside quotes is part of the path).
pub fn strip_yaml_value(rest: &str) -> &str {
    let rest = rest.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = rest.strip_prefix(quote)
            && let Some(end) = inner.find(quote)
        {
            return &inner[..end];
        }
    }
    // Unquoted: a comment starts at a `#` that opens the value or follows a space
    // or a tab. A `#` inside a token is part of the value.
    let comment = rest
        .match_indices('#')
        .map(|(at, _)| at)
        .find(|&at| at == 0 || rest[..at].ends_with([' ', '\t']));
    match comment {
        Some(at) => rest[..at].trim_end(),
        None => rest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique temp dir under the system temp root (NOT under $HOME, so the
    /// detect walk-up can't escape into a stray ancestor package.json). The
    /// startup-nanos component keeps names unique ACROSS suite runs: stale
    /// dirs accumulate, PIDs recycle, and a recycled-PID run re-entering a
    /// stale sibling inherits its old files (a stale `.yarnrc.yml` flips a
    /// pin test's resolution) — see tests/pm_shim.rs `tmp` for the post-mortem.
    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        static STARTED_NANOS: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
        let nanos = STARTED_NANOS.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        });
        let dir = std::env::temp_dir().join(format!(
            "nub-pm-{tag}-{}-{nanos:x}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_pkg(dir: &Path, json: &str) {
        std::fs::write(dir.join("package.json"), json).unwrap();
    }

    #[test]
    fn resolve_pin_reads_package_manager_then_dev_engines_then_none() {
        // 1. packageManager field is the primary source.
        let dir = tmpdir("pin-pkgmgr");
        write_pkg(&dir, r#"{"packageManager":"pnpm@9.1.0"}"#);
        assert_eq!(
            resolve_pin(&dir),
            Some(PmPin {
                pm: Pm::Pnpm,
                version: Some("9.1.0".to_string())
            })
        );

        // 2. No packageManager → devEngines.packageManager (object form).
        let dir = tmpdir("pin-devengines");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":{"name":"pnpm","version":"9.1.0"}}}"#,
        );
        assert_eq!(
            resolve_pin(&dir),
            Some(PmPin {
                pm: Pm::Pnpm,
                version: Some("9.1.0".to_string())
            })
        );

        // 3. Neither field → unpinned.
        let dir = tmpdir("pin-none");
        write_pkg(&dir, r#"{"name":"app"}"#);
        assert_eq!(resolve_pin(&dir), None);
    }

    #[test]
    fn yarn_classic_vs_berry_split_by_major_and_keeps_hash_suffix() {
        let dir = tmpdir("yarn-classic");
        write_pkg(&dir, r#"{"packageManager":"yarn@1.22.19"}"#);
        assert_eq!(resolve_pin(&dir).unwrap().pm, Pm::Yarn);

        let dir = tmpdir("yarn-berry");
        write_pkg(&dir, r#"{"packageManager":"yarn@3.0.0"}"#);
        assert_eq!(resolve_pin(&dir).unwrap().pm, Pm::YarnBerry);

        // The Corepack hash suffix is preserved byte-for-byte in `version`.
        let dir = tmpdir("yarn-hash");
        write_pkg(&dir, r#"{"packageManager":"yarn@4.2.2+sha512.abc"}"#);
        let pin = resolve_pin(&dir).unwrap();
        assert_eq!(pin.pm, Pm::YarnBerry);
        assert_eq!(pin.version.as_deref(), Some("4.2.2+sha512.abc"));
    }

    #[test]
    fn yarn_disambiguated_by_yarnrc_when_only_lockfile_present() {
        // With no usable version, `.yarnrc.yml` presence decides classic vs Berry —
        // the no-pin seam (see `classify_yarn`'s doc); no production caller yet.
        assert_eq!(
            classify_yarn(None, false),
            Pm::Yarn,
            "yarn.lock alone (no .yarnrc.yml) is classic"
        );
        assert_eq!(
            classify_yarn(None, true),
            Pm::YarnBerry,
            "a sibling .yarnrc.yml flips lockfile-only yarn to Berry"
        );
    }

    #[test]
    fn resolve_target_yarn_path_short_circuits_to_yarn_path() {
        let dir = tmpdir("target-yarnpath");
        // A committed Berry release + a Berry pin: yarnPath must win, never
        // Provision.
        write_pkg(&dir, r#"{"packageManager":"yarn@4.2.2"}"#);
        let release = dir.join(".yarn/releases");
        std::fs::create_dir_all(&release).unwrap();
        let release_file = release.join("yarn-4.2.2.cjs");
        std::fs::write(&release_file, "// yarn\n").unwrap();
        std::fs::write(
            dir.join(".yarnrc.yml"),
            "yarnPath: .yarn/releases/yarn-4.2.2.cjs\n",
        )
        .unwrap();

        assert_eq!(resolve_target(&dir), Some(PmTarget::YarnPath(release_file)));
    }

    #[test]
    fn berry_pin_without_yarn_path_provisions_from_either_field() {
        let dir = tmpdir("target-berry-bare");
        write_pkg(&dir, r#"{"packageManager":"yarn@4.2.2+sha512.abc"}"#);
        assert_eq!(
            resolve_target(&dir),
            Some(PmTarget::Provision(PmPin {
                pm: Pm::YarnBerry,
                version: Some("4.2.2+sha512.abc".to_string()),
            }))
        );

        // devEngines is range-capable: a caret range still classifies by its
        // major, rather than being ignored as a non-exact yarn spec.
        let dir = tmpdir("target-berry-devengines");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":{"name":"yarn","version":"^4.5.0"}}}"#,
        );
        assert_eq!(
            resolve_target(&dir),
            Some(PmTarget::Provision(PmPin {
                pm: Pm::YarnBerry,
                version: Some("^4.5.0".to_string()),
            }))
        );

        // A name-only yarn pin has no major; a `.yarnrc.yml` beside it (a file
        // only Berry reads) makes it Berry, and its absence leaves classic.
        let dir = tmpdir("target-yarn-name-only");
        write_pkg(&dir, r#"{"devEngines":{"packageManager":{"name":"yarn"}}}"#);
        assert_eq!(resolve_pin(&dir).unwrap().pm, Pm::Yarn);
        std::fs::write(dir.join(".yarnrc.yml"), "nodeLinker: node-modules\n").unwrap();
        assert_eq!(resolve_pin(&dir).unwrap().pm, Pm::YarnBerry);
        assert_eq!(
            resolve_target(&dir),
            Some(PmTarget::Provision(PmPin {
                pm: Pm::YarnBerry,
                version: None,
            }))
        );
    }

    #[test]
    fn unsupported_manager_and_missing_version_are_named_errors() {
        // bun is out of scope → error names the supported set.
        let dir = tmpdir("err-bun");
        write_pkg(&dir, r#"{"packageManager":"bun@1.1.0"}"#);
        // resolve_pin resolves the unusable pin as None (after warning on stderr —
        // see `present_but_unusable_pin_warns_once_and_resolves_unpinned`); the
        // underlying parser carries the message.
        let err = parse_spec("bun@1.1.0").unwrap_err().to_string();
        assert!(
            err.contains("npm, pnpm, and yarn"),
            "bun error must name the supported set, got: {err}"
        );
        assert_eq!(resolve_pin(&dir), None);

        // packageManager with no @version → error names the required form.
        let err = parse_spec("pnpm").unwrap_err().to_string();
        assert!(
            err.contains("name@version"),
            "missing-version error must name the form, got: {err}"
        );
    }

    #[test]
    fn url_version_spec_parses_as_name_only_no_version_pin() {
        // Corepack/pnpm accept a URL/git reference in the version slot
        // (`pnpm@https://…`) meaning "fetch this artifact" — there is no semver
        // to pin. nub treats it as name-only so the spec never reaches the
        // semver resolver (which aborted the run on the leading 'h').
        for spec in [
            "pnpm@https://github.com/pnpm/pnpm",
            "pnpm@git+https://github.com/pnpm/pnpm.git",
            "yarn@git@github.com:yarnpkg/berry.git",
            "pnpm@file:../local-pnpm.tgz",
        ] {
            let pin = parse_spec(spec).unwrap_or_else(|e| panic!("{spec} should parse: {e}"));
            assert_eq!(
                pin.version, None,
                "{spec} carries no version pin (URL reference)"
            );
        }

        // A normal exact pin and the Corepack hash suffix are NOT URLs and keep
        // their verbatim version — the URL guard must not swallow them.
        assert_eq!(
            parse_spec("pnpm@9.1.0").unwrap().version.as_deref(),
            Some("9.1.0")
        );
        assert_eq!(
            parse_spec("yarn@4.2.2+sha512.abc")
                .unwrap()
                .version
                .as_deref(),
            Some("4.2.2+sha512.abc")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_manifest_is_edited_at_its_target_and_stays_a_link() {
        let shared = tmpdir("manifest-target");
        write_pkg(&shared, "{\n  \"name\": \"app\"\n}\n");
        let proj = tmpdir("manifest-link");
        std::os::unix::fs::symlink(shared.join("package.json"), proj.join("package.json")).unwrap();

        write_declared_pm("pnpm", "9.1.0", "abc", &proj, false).unwrap();

        let link = std::fs::symlink_metadata(proj.join("package.json")).unwrap();
        assert!(
            link.file_type().is_symlink(),
            "the link must survive the edit"
        );
        let target: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(shared.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            target["packageManager"].as_str(),
            Some("pnpm@9.1.0+sha512.abc"),
            "the shared target carries the edit"
        );
    }

    #[test]
    fn write_declared_pm_preserves_siblings_and_errors_without_package_json() {
        let dir = tmpdir("write-pin");
        write_pkg(
            &dir,
            "{\n  \"name\": \"app\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  }\n}\n",
        );
        let written = write_declared_pm("pnpm", "9.1.0", "abc", &dir, true)
            .unwrap()
            .path;
        assert_eq!(written, dir.join("package.json"));

        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&written).unwrap()).unwrap();
        assert_eq!(
            manifest["packageManager"].as_str(),
            Some("pnpm@9.1.0+sha512.abc"),
            "the pin is written"
        );
        assert_eq!(
            manifest["name"].as_str(),
            Some("app"),
            "sibling keys survive the round-trip"
        );
        assert_eq!(
            manifest["scripts"]["build"].as_str(),
            Some("tsc"),
            "nested sibling keys survive the round-trip"
        );

        // No package.json at the target dir → error, never create one.
        let empty = tmpdir("write-pin-empty");
        let err = write_declared_pm("npm", "10.0.0", "abc", &empty, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no package.json"),
            "missing-manifest error must say so, got: {err}"
        );
        assert!(
            !empty.join("package.json").exists(),
            "write_declared_pm must not scaffold a package.json"
        );
    }

    #[test]
    fn write_declared_pm_reads_through_a_utf8_bom_and_rewrites_bom_free() {
        // A BOM-prefixed manifest (Windows editors / PowerShell 5.1) must parse
        // for the pin write, not error at the read-modify-write seam — and the
        // rewrite is emitted BOM-free (npm/pnpm write without one).
        let dir = tmpdir("write-pin-bom");
        write_pkg(&dir, "\u{feff}{\n  \"name\": \"app\"\n}\n");
        let written = write_declared_pm("pnpm", "9.1.0", "abc", &dir, false)
            .unwrap()
            .path;
        let bytes = std::fs::read(&written).unwrap();
        assert!(
            !bytes.starts_with(b"\xEF\xBB\xBF"),
            "the rewrite must not carry a BOM"
        );
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            manifest["packageManager"].as_str(),
            Some("pnpm@9.1.0+sha512.abc"),
        );
        assert_eq!(manifest["name"].as_str(), Some("app"));
    }

    #[test]
    fn keeping_dev_engines_preserves_a_hand_written_range_while_the_record_bumps() {
        // The pair semantics under `nub pm update`: devEngines is the user's
        // INTENT, packageManager the resolved record. A hand-written range
        // (">=9 <10" — not nub's ^x.y.z shape) plus its sibling keys must
        // survive verbatim while packageManager gets the fresh exact + hash.
        let dir = tmpdir("keep-range");
        write_pkg(
            &dir,
            r#"{"packageManager":"pnpm@9.1.0+sha512.old","devEngines":{"packageManager":{"name":"pnpm","version":">=9 <10","onFail":"error"}}}"#,
        );
        write_declared_pm("pnpm", "9.15.0", "new", &dir, false).unwrap();

        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["packageManager"].as_str(),
            Some("pnpm@9.15.0+sha512.new"),
            "the resolved record always advances"
        );
        let dev = &manifest["devEngines"]["packageManager"];
        assert_eq!(
            dev["version"].as_str(),
            Some(">=9 <10"),
            "the hand-written range is the user's intent and stays verbatim"
        );
        assert_eq!(
            dev["onFail"].as_str(),
            Some("error"),
            "sibling keys of the kept entry survive too — the entry is untouched"
        );

        // The shape gate the caller keys on: only nub's own ^<exact> is
        // rewritable; everything else is hand-written.
        assert!(nub_shaped_range("^9.1.0"));
        for hand_written in [">=9 <10", "~9.2", "^9", "9.x", "*"] {
            assert!(
                !nub_shaped_range(hand_written),
                "{hand_written:?} must read as hand-written"
            );
        }
    }

    #[test]
    fn update_moves_only_the_dev_engines_ranges_nub_writes() {
        // Nub's own pairs move with the pin.
        assert!(update_rewrites_dev_engines(
            "pnpm",
            Some("^9.1.0"),
            Some("9.1.0+sha512.ab"),
            Some("warn")
        ));
        assert!(update_rewrites_dev_engines(
            "pnpm",
            Some("11.29.0"),
            Some("11.29.0"),
            Some("warn")
        ));
        assert!(update_rewrites_dev_engines(
            "pnpm",
            None,
            Some("9.1.0"),
            None
        ));
        // `pnpm init` writes a caret range with no packageManager: the user's.
        assert!(!update_rewrites_dev_engines(
            "pnpm",
            Some("^11.8.0"),
            None,
            Some("download")
        ));
        // A caret over another version, or a hand-written range, stays too.
        assert!(!update_rewrites_dev_engines(
            "pnpm",
            Some("^11.8.0"),
            Some("11.29.0"),
            Some("warn")
        ));
        assert!(!update_rewrites_dev_engines(
            "pnpm",
            Some(">=11.20.0 <12"),
            Some("11.29.0"),
            Some("warn")
        ));
        // A second update of an authored `^11.29.0` under `onFail: "ignore"`
        // finds the hashed pin the first one left; that is not Nub's pair, which
        // always carries `onFail: "warn"`.
        for on_fail in [Some("ignore"), Some("download"), None] {
            assert!(!update_rewrites_dev_engines(
                "pnpm",
                Some("^11.29.0"),
                Some("11.29.0+sha512.ab"),
                on_fail
            ));
        }
    }

    #[test]
    fn pin_is_read_and_written_at_the_workspace_root_from_a_member() {
        // A monorepo pins `packageManager` once at the root; a member's package.json
        // carries none. Resolving from the member must still find the root pin (read
        // symmetric with write), and a committed Berry release lives at the root too.
        let root = tmpdir("ws-root");
        write_pkg(
            &root,
            r#"{"packageManager":"yarn@4.2.2","workspaces":["packages/*"]}"#,
        );
        let release = root.join(".yarn/releases");
        std::fs::create_dir_all(&release).unwrap();
        let release_file = release.join("yarn-4.2.2.cjs");
        std::fs::write(&release_file, "// yarn\n").unwrap();
        std::fs::write(
            root.join(".yarnrc.yml"),
            "yarnPath: .yarn/releases/yarn-4.2.2.cjs\n",
        )
        .unwrap();

        let member = root.join("packages").join("app");
        std::fs::create_dir_all(&member).unwrap();
        write_pkg(&member, r#"{"name":"@mono/app"}"#);

        // Pin reads the root field even though the member has none.
        assert_eq!(
            resolve_pin(&member).unwrap().pm,
            Pm::YarnBerry,
            "resolve_pin must walk to the workspace root for the pin"
        );
        // yarnPath resolves at the root, with its relative path joined onto the root.
        assert_eq!(
            resolve_target(&member),
            Some(PmTarget::YarnPath(release_file)),
            "the committed Berry release at the workspace root must resolve from a member"
        );
        // A `nub pm use` in the member writes to the SAME root file resolve reads.
        assert_eq!(
            write_declared_pm("pnpm", "9.1.0", "abc", &member, true)
                .unwrap()
                .path,
            root.join("package.json")
        );
    }

    #[test]
    fn yarn_dist_tag_pin_is_rejected_naming_the_numeric_version_rule() {
        // A non-numeric yarn version (`yarn@stable`, `yarn@berry`) can't be split
        // into classic-vs-Berry — so the parser errors here rather than silently
        // misclassifying it as classic and attempting a doomed classic-tarball
        // provision.
        for spec in ["yarn@stable", "yarn@berry"] {
            let err = parse_spec(spec).unwrap_err().to_string();
            assert!(
                err.contains("dist-tags"),
                "{spec} must be rejected naming the dist-tag rule, got: {err}"
            );
        }
        // An exact version classifies by its major.
        assert_eq!(parse_spec("yarn@4.2.2").unwrap().pm, Pm::YarnBerry);
        assert_eq!(parse_spec("yarn@1.22.19").unwrap().pm, Pm::Yarn);
    }

    #[test]
    fn package_manager_range_resolves_and_warns_only_where_pnpm_drops_it() {
        // A range or partial version in `packageManager` resolves for npm, pnpm
        // and Yarn alike. pnpm 10+ ignores one itself, so only those pins warn.
        let read = |spec: &str| pin_from_manifest(&serde_json::json!({ "packageManager": spec }));
        for spec in ["pnpm@10", "pnpm@^10.2.0", "pnpm@11", "pnpm@latest"] {
            let r = read(spec);
            let (pin, source) = r.pin.expect("a pnpm range must still resolve");
            assert_eq!((pin.pm, source), (Pm::Pnpm, PinSource::PackageManager));
            assert_eq!(
                r.warnings,
                vec![PinWarning::RangeInPackageManager {
                    spec: spec.to_string()
                }],
                "{spec}: pnpm 10+ drops a non-exact packageManager, so nub must say so"
            );
            assert!(
                r.warnings[0]
                    .to_string()
                    .contains("devEngines.packageManager"),
                "the warning must point at devEngines"
            );
        }
        for (spec, pm) in [
            ("pnpm@9", Pm::Pnpm),
            ("pnpm@^9.1.0", Pm::Pnpm),
            ("npm@10", Pm::Npm),
            ("yarn@1", Pm::Yarn),
            ("yarn@^4", Pm::YarnBerry),
            ("pnpm@10.0.0", Pm::Pnpm),
            ("pnpm@11.5.3+sha512.ab12", Pm::Pnpm),
        ] {
            let r = read(spec);
            let (pin, _) = r.pin.unwrap_or_else(|| panic!("{spec} must resolve"));
            assert_eq!(pin.pm, pm, "{spec}");
            assert_eq!(pin.version.as_deref(), spec.split_once('@').map(|(_, v)| v));
            assert!(
                r.warnings.is_empty(),
                "{spec} must not warn: {:?}",
                r.warnings
            );
        }
    }

    #[test]
    fn yarn_path_value_drops_inline_comments_and_honors_quotes() {
        // The single yarnPath reader must not fold a trailing ` # comment` into the
        // path, and must take a quoted value (with spaces) verbatim.
        assert_eq!(
            strip_yaml_value(" .yarn/releases/y.cjs"),
            ".yarn/releases/y.cjs"
        );
        assert_eq!(
            strip_yaml_value(" .yarn/releases/y.cjs # pinned"),
            ".yarn/releases/y.cjs",
            "an inline comment must not become part of the path"
        );
        assert_eq!(
            strip_yaml_value(r#" ".yarn/releases/with space.cjs""#),
            ".yarn/releases/with space.cjs",
            "a quoted value keeps its spaces and is taken verbatim"
        );
        // YAML separates a comment with a space or a tab, and a `#` inside a
        // token belongs to the value.
        assert_eq!(strip_yaml_value(" pnp\t# linker"), "pnp");
        assert_eq!(strip_yaml_value(" a#b # c"), "a#b");
        assert_eq!(strip_yaml_value(" # nothing set"), "");

        // End to end: a commented yarnPath still resolves to the real release path.
        let dir = tmpdir("yarnpath-comment");
        write_pkg(&dir, r#"{"packageManager":"yarn@4.2.2"}"#);
        let release = dir.join(".yarn/releases");
        std::fs::create_dir_all(&release).unwrap();
        let release_file = release.join("yarn-4.2.2.cjs");
        std::fs::write(&release_file, "// yarn\n").unwrap();
        std::fs::write(
            dir.join(".yarnrc.yml"),
            "yarnPath: .yarn/releases/yarn-4.2.2.cjs # committed Berry\n",
        )
        .unwrap();
        assert_eq!(resolve_target(&dir), Some(PmTarget::YarnPath(release_file)));
    }

    #[test]
    fn present_but_unusable_pin_warns_once_and_resolves_unpinned() {
        // A yarn dist-tag in `packageManager` is unusable (classify needs a major
        // for the classic/Berry split) — it must resolve as unpinned WITH exactly
        // one structured warning naming the field, the raw spec, and the reason.
        // The warning vec holds exactly that one entry.
        let manifest: serde_json::Value =
            serde_json::from_str(r#"{"packageManager":"yarn@stable"}"#).unwrap();
        let resolved = pin_from_manifest(&manifest);
        assert!(
            resolved.pin.is_none(),
            "an unusable pin resolves as unpinned"
        );
        match resolved.warnings.as_slice() {
            [
                PinWarning::Ignored {
                    field: PinField::PackageManager,
                    spec,
                    reason,
                },
            ] => {
                assert_eq!(spec, "yarn@stable", "the warning carries the raw spec");
                assert!(
                    reason.contains("dist-tags"),
                    "the reason names the dist-tag rule, got: {reason}"
                );
            }
            other => panic!("expected one packageManager Ignored warning, got: {other:?}"),
        }

        // devEngines admits a range, but a dist-tag still can't be split into
        // classic-vs-Berry — it warns the same way, naming its field.
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"devEngines":{"packageManager":{"name":"yarn","version":"stable"}}}"#,
        )
        .unwrap();
        let resolved = pin_from_manifest(&manifest);
        assert!(resolved.pin.is_none());
        assert!(
            matches!(
                resolved.warnings.as_slice(),
                [PinWarning::Ignored {
                    field: PinField::DevEngines,
                    ..
                }]
            ),
            "an unusable devEngines pin warns naming its field, got: {:?}",
            resolved.warnings
        );

        // Absent fields are NOT a warning — unpinned is a valid, silent state.
        let manifest: serde_json::Value = serde_json::from_str(r#"{"name":"app"}"#).unwrap();
        let resolved = pin_from_manifest(&manifest);
        assert!(resolved.pin.is_none());
        assert!(resolved.warnings.is_empty());

        // The Ignored warning's Display is the stderr line the CLI prints.
        assert_eq!(
            PinWarning::Ignored {
                field: PinField::PackageManager,
                spec: "yarn@^4".to_string(),
                reason: "boom".to_string(),
            }
            .to_string(),
            "nub: ignoring packageManager \"yarn@^4\": boom"
        );
    }

    #[test]
    fn resolution_reports_the_true_pin_source() {
        // A devEngines-only pin must report devEngines.packageManager, not
        // packageManager — the mislabel the provenance enum fixes.
        let dir = tmpdir("src-devengines");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":{"name":"pnpm","version":"9.1.0"}}}"#,
        );
        let r = resolve_pin_with_source(&dir).unwrap();
        assert_eq!(r.source, PinSource::DevEngines);
        assert_eq!(r.pin.pm, Pm::Pnpm);
        assert_eq!(
            r.source.to_string(),
            "devEngines.packageManager",
            "the Display is the phrase `nub pm which` prints after 'resolved from '"
        );

        // A packageManager pin reports packageManager.
        let dir = tmpdir("src-pkgmgr");
        write_pkg(&dir, r#"{"packageManager":"pnpm@9.1.0"}"#);
        let r = resolve_target_with_source(&dir).unwrap();
        assert_eq!(r.source, PinSource::PackageManager);
        assert_eq!(PinSource::PackageManager.to_string(), "packageManager");

        // A committed yarnPath reports the yarnPath source and never reads a
        // pin field (so no warnings).
        let dir = tmpdir("src-yarnpath");
        write_pkg(&dir, r#"{"name":"app"}"#);
        let release = dir.join(".yarn/releases");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join("yarn-4.2.2.cjs"), "// yarn\n").unwrap();
        std::fs::write(
            dir.join(".yarnrc.yml"),
            "yarnPath: .yarn/releases/yarn-4.2.2.cjs\n",
        )
        .unwrap();
        let r = resolve_target_with_source(&dir).unwrap();
        assert_eq!(r.source, PinSource::YarnPath);
        assert!(r.warnings.is_empty());
        assert_eq!(PinSource::YarnPath.to_string(), ".yarnrc.yml yarnPath");
    }

    #[test]
    fn disagreeing_package_manager_and_dev_engines_warn_with_package_manager_winning() {
        // Different PM named in each field → a Name disagreement; the pin still
        // resolves to packageManager (the field nub executes).
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"packageManager":"pnpm@9.1.0","devEngines":{"packageManager":{"name":"yarn","version":"^4"}}}"#,
        )
        .unwrap();
        let resolved = pin_from_manifest(&manifest);
        assert_eq!(resolved.pin.unwrap().0.pm, Pm::Pnpm);
        match resolved.warnings.as_slice() {
            [
                PinWarning::Disagreement {
                    package_manager,
                    dev_engines,
                    kind: DisagreementKind::Name,
                },
            ] => {
                assert_eq!(package_manager, "pnpm@9.1.0");
                assert_eq!(dev_engines, "yarn@^4");
            }
            other => panic!("expected a Name disagreement, got: {other:?}"),
        }

        // Same PM, but packageManager's exact version is outside the devEngines
        // range → a Version disagreement.
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"packageManager":"pnpm@9.1.0","devEngines":{"packageManager":{"name":"pnpm","version":"^10"}}}"#,
        )
        .unwrap();
        let resolved = pin_from_manifest(&manifest);
        assert!(matches!(
            resolved.warnings.as_slice(),
            [PinWarning::Disagreement {
                kind: DisagreementKind::Version,
                ..
            }]
        ));

        // An array accepts the pin when any entry naming its manager does, in
        // either order; it warns only when none does.
        for entries in [
            r#"[{"name":"npm","version":"^10.0.0"},{"name":"npm","version":"^11.0.0"}]"#,
            r#"[{"name":"npm","version":"^11.0.0"},{"name":"npm","version":"^10.0.0"}]"#,
        ] {
            let manifest: serde_json::Value = serde_json::from_str(&format!(
                r#"{{"packageManager":"npm@11.2.0","devEngines":{{"packageManager":{entries}}}}}"#
            ))
            .unwrap();
            assert!(
                pin_from_manifest(&manifest).warnings.is_empty(),
                "{entries}: the ^11 entry accepts npm@11.2.0"
            );
        }
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"packageManager":"npm@11.2.0","devEngines":{"packageManager":[{"name":"npm","version":"^9.0.0"},{"name":"pnpm"},{"name":"npm","version":"^10.0.0"}]}}"#,
        )
        .unwrap();
        match pin_from_manifest(&manifest).warnings.as_slice() {
            [
                PinWarning::Disagreement {
                    dev_engines,
                    kind: DisagreementKind::Version,
                    ..
                },
            ] => assert_eq!(dev_engines, "npm@^9.0.0, npm@^10.0.0"),
            other => panic!("no npm entry accepts npm@11.2.0, so a Version warning: {other:?}"),
        }

        // In range → no warning (and the hash suffix is stripped before the
        // satisfaction check).
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"packageManager":"pnpm@9.1.0+sha512.abc","devEngines":{"packageManager":{"name":"pnpm","version":"^9.0.0"}}}"#,
        )
        .unwrap();
        assert!(
            pin_from_manifest(&manifest).warnings.is_empty(),
            "an in-range exact version (hash suffix ignored) must not warn"
        );

        // A name-only devEngines entry constrains only the name; a matching name
        // with no range is not a checkable version disagreement.
        let manifest: serde_json::Value = serde_json::from_str(
            r#"{"packageManager":"pnpm@9.1.0","devEngines":{"packageManager":{"name":"pnpm"}}}"#,
        )
        .unwrap();
        assert!(pin_from_manifest(&manifest).warnings.is_empty());

        // The two Disagreement Displays both end by naming what nub runs.
        let name = PinWarning::Disagreement {
            package_manager: "pnpm@9.1.0".to_string(),
            dev_engines: "yarn@^4".to_string(),
            kind: DisagreementKind::Name,
        }
        .to_string();
        assert!(
            name.contains("different package managers")
                && name.contains("running packageManager \"pnpm@9.1.0\""),
            "name-disagreement Display, got: {name}"
        );
        let version = PinWarning::Disagreement {
            package_manager: "pnpm@9.1.0".to_string(),
            dev_engines: "pnpm@^10".to_string(),
            kind: DisagreementKind::Version,
        }
        .to_string();
        assert!(
            version.contains("outside the devEngines.packageManager range")
                && version.contains("running packageManager"),
            "version-disagreement Display, got: {version}"
        );
    }

    #[test]
    fn pnpm_11_dev_engines_repeats_the_pin() {
        // pnpm 11 warns on every command unless packageManager and
        // devEngines.packageManager hold the same exact version with no hash;
        // pnpm 10 keeps the hashed pin and the caret range.
        let dir = tmpdir("pnpm11-pair");
        write_pkg(&dir, "{\n  \"name\": \"app\"\n}\n");
        let write = write_declared_pm("pnpm", "11.5.3", "abc123", &dir, true).unwrap();
        assert_eq!(write.dev_engines_range.as_deref(), Some("11.5.3"));
        assert!(!write.pin_hashed);
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(m["packageManager"].as_str(), Some("pnpm@11.5.3"));
        assert_eq!(
            m["devEngines"]["packageManager"]["version"].as_str(),
            Some("11.5.3"),
            "the two fields must agree exactly, with no hash on either"
        );

        let write = write_declared_pm("pnpm", "10.12.1", "abc123", &dir, true).unwrap();
        assert_eq!(write.dev_engines_range.as_deref(), Some("^10.12.1"));
        assert!(write.pin_hashed);

        // `nub pm update` reads that pair (also `pnpm init`'s) as moving
        // together; a range, a different version, an older pnpm, or another
        // manager is not that pair.
        assert!(is_pnpm_11_pair("pnpm", "11.5.3", "11.5.3"));
        assert!(!is_pnpm_11_pair("pnpm", "^11.5.3", "11.5.3+sha512.abc123"));
        assert!(!is_pnpm_11_pair("pnpm", "11.5.2", "11.5.3"));
        assert!(!is_pnpm_11_pair("pnpm", "10.12.1", "10.12.1"));
        assert!(!is_pnpm_11_pair("npm", "10.9.2", "10.9.2"));

        // A pin-only write (update under a hand-written range) keeps the hash.
        let write = write_declared_pm("pnpm", "11.5.3", "abc123", &dir, false).unwrap();
        assert!(write.pin_hashed);
    }

    #[test]
    fn write_declared_pm_maintains_dev_engines_for_use_and_leaves_it_for_update() {
        // The identity-setting write (maintain=true): packageManager gets the
        // exact+hash record AND devEngines.packageManager is rewritten
        // wholesale to {name, ^exact, onFail:"warn"} — onFail:warn is
        // load-bearing (npm 11 EBADDEVENGINES would otherwise hard-break
        // teammates' npx). devEngines siblings survive untouched.
        let dir = tmpdir("pair");
        write_pkg(
            &dir,
            concat!(
                "{\n",
                "  \"name\": \"app\",\n",
                "  \"devEngines\": {\n",
                "    \"runtime\": { \"name\": \"node\", \"version\": \"^22\" },\n",
                "    \"cpu\": { \"name\": \"arm64\" },\n",
                "    \"packageManager\": { \"name\": \"npm\", \"version\": \"10.0.0\" }\n",
                "  }\n",
                "}\n"
            ),
        );
        let write = write_declared_pm("pnpm", "9.1.0", "abc123", &dir, true).unwrap();
        assert_eq!(write.dev_engines_range.as_deref(), Some("^9.1.0"));
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(
            m["packageManager"].as_str(),
            Some("pnpm@9.1.0+sha512.abc123"),
            "packageManager carries the exact version + artifact hash"
        );
        assert_eq!(
            m["devEngines"]["packageManager"],
            serde_json::json!({"name": "pnpm", "version": "^9.1.0", "onFail": "warn"}),
            "use rewrites devEngines wholesale beside the pin"
        );
        assert_eq!(
            m["devEngines"]["runtime"]["version"].as_str(),
            Some("^22"),
            "devEngines.runtime sibling survives"
        );
        assert_eq!(
            m["devEngines"]["cpu"]["name"].as_str(),
            Some("arm64"),
            "devEngines.cpu sibling survives"
        );

        // use on a manifest WITHOUT devEngines creates it (the never-create
        // rule was killed 2026-06-10 — devEngines is the range + policy
        // npm/pnpm enforce natively).
        let dir = tmpdir("pair-fresh");
        write_pkg(&dir, "{\n  \"name\": \"app\"\n}\n");
        let write = write_declared_pm("yarn", "1.22.19", "fff", &dir, true).unwrap();
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(
            m["devEngines"]["packageManager"],
            serde_json::json!({"name": "yarn", "version": "^1.22.19", "onFail": "warn"})
        );

        // The pin-only write (maintain=false — `nub pm update`): an existing
        // devEngines range is the USER'S constraint update floats within, so
        // it survives byte-verbatim; an absent one is not created.
        let dir = tmpdir("pair-update");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":{"name":"pnpm","version":"^9","onFail":"download"}}}"#,
        );
        let write = write_declared_pm("pnpm", "9.1.0", "aa", &dir, false).unwrap();
        assert_eq!(write.dev_engines_range, None);
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(
            m["devEngines"]["packageManager"],
            serde_json::json!({"name": "pnpm", "version": "^9", "onFail": "download"}),
            "update must leave the user's devEngines constraint verbatim"
        );
        let dir = tmpdir("pair-update-fresh");
        write_pkg(&dir, "{\n  \"name\": \"app\"\n}\n");
        write_declared_pm("pnpm", "9.1.0", "aa", &dir, false).unwrap();
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap())
                .unwrap();
        assert!(
            m.get("devEngines").is_none(),
            "the pin-only write must not create devEngines"
        );

        // A range/tag must be resolved BEFORE the write — the writer fails closed
        // rather than committing a `packageManager` value corepack chokes on.
        for bad in ["^9", "latest", "9.1.0+sha512.abc"] {
            let err = write_declared_pm("pnpm", bad, "aa", &dir, true)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("exact resolved version"),
                "\"{bad}\" must be rejected naming the exact-version rule, got: {err}"
            );
        }
    }

    #[test]
    fn pair_write_preserves_indent_style_and_trailing_newline_byte_for_byte() {
        // A pin write must not reformat the manifest: the detected indent unit
        // (2-space / 4-space / tab) and the trailing-newline state are reproduced
        // exactly — the only diff is the two pin keys. Byte-equality, so any
        // reformat shows up verbatim in the failure output.
        fn render(lines: &[(usize, &str)], indent: &str, trailing_newline: bool) -> String {
            let mut s = lines
                .iter()
                .map(|(depth, line)| format!("{}{line}", indent.repeat(*depth)))
                .collect::<Vec<_>>()
                .join("\n");
            if trailing_newline {
                s.push('\n');
            }
            s
        }
        let input: &[(usize, &str)] = &[
            (0, "{"),
            (1, r#""name": "app","#),
            (1, r#""devEngines": {"#),
            (2, r#""os": {"#),
            (3, r#""name": "darwin""#),
            (2, "}"),
            (1, "}"),
            (0, "}"),
        ];
        let expected: &[(usize, &str)] = &[
            (0, "{"),
            (1, r#""name": "app","#),
            (1, r#""devEngines": {"#),
            (2, r#""os": {"#),
            (3, r#""name": "darwin""#),
            (2, "}"),
            (1, "},"),
            (1, r#""packageManager": "pnpm@9.1.0+sha512.cafe01""#),
            (0, "}"),
        ];
        // Tab + no trailing newline in one case: both detections are independent.
        for (indent, trailing) in [("  ", true), ("    ", true), ("\t", false)] {
            let dir = tmpdir("pair-fmt");
            write_pkg(&dir, &render(input, indent, trailing));
            let path = write_declared_pm("pnpm", "9.1.0", "cafe01", &dir, false)
                .unwrap()
                .path;
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                render(expected, indent, trailing),
                "indent {indent:?} / trailing newline {trailing} must be preserved"
            );
        }
    }

    #[test]
    fn pair_write_preserves_line_endings_and_trailing_newline_state() {
        // A pin write must not flip a CRLF manifest to LF (that reads as a
        // whole-file diff in git), and must match the source's trailing-newline
        // presence exactly. Four combinations of {CRLF, LF} × {trailing nl,
        // none}; byte-equality so any drift shows verbatim in the failure.
        let body = [
            r#"{"#,
            r#"  "name": "app","#,
            r#"  "packageManager": "pnpm@9.1.0+sha512.cafe""#,
            r#"}"#,
        ];
        // The input already carries a pin; the writer replaces it in place
        // (devEngines is never created). Build the expected output by hand so
        // the assertion is on real bytes, not a re-serialization.
        let expected_lines = [
            r#"{"#,
            r#"  "name": "app","#,
            r#"  "packageManager": "pnpm@9.2.0+sha512.beef""#,
            r#"}"#,
        ];

        for crlf in [false, true] {
            for trailing in [false, true] {
                let nl = if crlf { "\r\n" } else { "\n" };
                let mut input = body.join(nl);
                if trailing {
                    input.push_str(nl);
                }
                let mut want = expected_lines.join(nl);
                if trailing {
                    want.push_str(nl);
                }

                let dir = tmpdir("pair-eol");
                write_pkg(&dir, &input);
                let path = write_declared_pm("pnpm", "9.2.0", "beef", &dir, false)
                    .unwrap()
                    .path;
                let got = std::fs::read_to_string(&path).unwrap();
                assert_eq!(
                    got, want,
                    "crlf={crlf} trailing_newline={trailing} must round-trip byte-for-byte"
                );
                // Cross-check the negatives directly: an LF write has no `\r`; a
                // no-trailing-newline write doesn't end in a newline.
                if !crlf {
                    assert!(!got.contains('\r'), "an LF source must stay LF");
                }
                assert_eq!(
                    got.ends_with('\n'),
                    trailing,
                    "trailing-newline presence must match the source"
                );
            }
        }
    }

    #[test]
    fn write_declared_pm_replaces_atomically_and_leaves_no_temp_file() {
        // The rewrite goes through a sibling temp + rename; on success no `.tmp`
        // litter remains, and the target holds exactly the new pin.
        let dir = tmpdir("write-atomic");
        write_pkg(&dir, "{\n  \"name\": \"app\"\n}\n");
        write_declared_pm("npm", "10.9.0", "abc", &dir, true).unwrap();

        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp") || n.starts_with(".package.json"))
            .collect();
        assert!(
            leftover.is_empty(),
            "the atomic rename must leave no temp file behind, found: {leftover:?}"
        );
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["packageManager"].as_str(),
            Some("npm@10.9.0+sha512.abc")
        );
    }

    #[test]
    fn write_declared_pm_splices_the_array_form_in_place() {
        // The devEngines spec allows the array form ("any of these"). The
        // maintained write splices: the entry naming this PM is replaced in
        // place (appended when absent) and the user's OTHER declared managers
        // survive — they're the user's data, not ours. No split-brain risk:
        // identity resolution is declared-first off `packageManager`, which
        // this write always sets to the one governing pin.
        let dir = tmpdir("pair-array");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":[{"name":"bun","onFail":"ignore"},{"name":"npm","version":"10.0.0"}]}}"#,
        );
        let write = write_declared_pm("pnpm", "9.1.0", "abc", &dir, true).unwrap();
        assert_eq!(write.dev_engines_range.as_deref(), Some("^9.1.0"));
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(
            m["devEngines"]["packageManager"],
            serde_json::json!([
                {"name": "bun", "onFail": "ignore"},
                {"name": "npm", "version": "10.0.0"},
                {"name": "pnpm", "version": "^9.1.0", "onFail": "warn"}
            ]),
            "absent from the array → appended; the other declared managers survive"
        );
        // Re-running with a new version splices the existing pnpm entry in
        // place rather than appending a duplicate.
        write_declared_pm("pnpm", "9.2.0", "def", &dir, true).unwrap();
        let m: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&write.path).unwrap()).unwrap();
        assert_eq!(
            m["devEngines"]["packageManager"][2],
            serde_json::json!({"name": "pnpm", "version": "^9.2.0", "onFail": "warn"}),
            "present in the array → replaced in place, position kept"
        );
        assert_eq!(
            m["devEngines"]["packageManager"].as_array().map(Vec::len),
            Some(3),
            "no duplicate entry on re-run"
        );
    }

    #[test]
    fn project_pm_identity_sees_channels_resolve_pin_reads_as_unpinned() {
        // (a) A Berry project pinned solely via a committed yarnPath (no
        // packageManager field) — resolve_pin says unpinned, but the identity is
        // yarn Berry (declared-first identity per the PM identity policy).
        let dir = tmpdir("ident-yarnpath");
        write_pkg(&dir, r#"{"name":"app"}"#);
        let release = dir.join(".yarn/releases");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join("yarn-4.2.2.cjs"), "// yarn\n").unwrap();
        std::fs::write(
            dir.join(".yarnrc.yml"),
            "yarnPath: .yarn/releases/yarn-4.2.2.cjs\n",
        )
        .unwrap();
        assert_eq!(
            resolve_pin(&dir),
            None,
            "no pin field — resolve_pin is None"
        );
        assert_eq!(
            project_pm_identity(&dir),
            Some(PmIdentity {
                name: "yarn".to_string(),
                berry: true
            }),
            "a committed yarnPath IS a yarn-Berry identity"
        );

        // (b) A present-but-unusable spec still names its PM (`yarn@stable` is a
        // dist-tag with no major to classify by).
        let dir = tmpdir("ident-range");
        write_pkg(&dir, r#"{"packageManager":"yarn@stable"}"#);
        assert_eq!(
            project_pm_identity(&dir).map(|i| i.name),
            Some("yarn".to_string()),
            "an unusable version must not erase the PM identity"
        );

        // (c) An out-of-scope manager still names itself; a Berry pin reads as
        // berry; no channel at all is None.
        let dir = tmpdir("ident-bun");
        write_pkg(&dir, r#"{"packageManager":"bun@1.1.0"}"#);
        assert_eq!(
            project_pm_identity(&dir),
            Some(PmIdentity {
                name: "bun".to_string(),
                berry: false
            })
        );
        let dir = tmpdir("ident-berry");
        write_pkg(&dir, r#"{"packageManager":"yarn@4.2.2"}"#);
        assert_eq!(
            project_pm_identity(&dir),
            Some(PmIdentity {
                name: "yarn".to_string(),
                berry: true
            })
        );
        let dir = tmpdir("ident-none");
        write_pkg(&dir, r#"{"name":"app"}"#);
        assert_eq!(project_pm_identity(&dir), None);

        // (d) devEngines array form. Several distinct tools are "any of these",
        // so no single identity in either order (the lockfile decides); one tool,
        // repeated, is that tool.
        for array in [
            r#"[{"name":"bun"},{"name":"pnpm","version":"^9"}]"#,
            r#"[{"name":"pnpm","version":"^9"},{"name":"bun"}]"#,
        ] {
            let dir = tmpdir("ident-array");
            write_pkg(
                &dir,
                &format!(r#"{{"devEngines":{{"packageManager":{array}}}}}"#),
            );
            assert_eq!(project_pm_identity(&dir), None, "{array}");
            // The tool the lockfile then picks still has a declared version.
            assert_eq!(
                declared_pm_version(&dir, "pnpm").as_deref(),
                Some("^9"),
                "{array}"
            );
            assert_eq!(declared_pm_version(&dir, "bun"), None, "{array}");
        }
        let dir = tmpdir("ident-array-one-tool");
        write_pkg(
            &dir,
            r#"{"devEngines":{"packageManager":[{"name":"pnpm","version":"^9"},{"name":"pnpm","version":"^9"}]}}"#,
        );
        assert_eq!(
            project_pm_identity(&dir).map(|i| i.name),
            Some("pnpm".to_string())
        );
    }
}
