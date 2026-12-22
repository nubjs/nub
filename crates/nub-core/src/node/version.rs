//! Node.js version parsing and comparison, backed by the `semver` crate.

use std::fmt;
use std::str::FromStr;

use crate::tool_range::ToolRange;

/// A parsed Node.js version. Wraps `semver::Version` for correct ordering,
/// display, and parsing (handles `v` prefix and prerelease). Build metadata is
/// dropped: it never tells two releases apart, and no download carries it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeVersion(pub semver::Version);

impl NodeVersion {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self(semver::Version::new(
            major as u64,
            minor as u64,
            patch as u64,
        ))
    }

    pub(crate) fn major(&self) -> u64 {
        self.0.major
    }

    /// The minimum Node version Nub supports at all. Below this, Nub
    /// hard-errors before spawning — the user must upgrade Node or run
    /// plain `node` directly. See
    /// `internal/research/supported-node-versions.md` for the rationale
    /// (no hook API exists below 18.19 that can carry Nub's feature
    /// surface).
    const MIN_SUPPORTED: Self = Self::new(18, 19, 0);

    /// The minimum Node version for Nub's fast-path augmented mode
    /// (sync `module.registerHooks`) on every line except 23.x — see
    /// [`Self::MIN_AUGMENTED_23`]. Supported versions below the fast tier
    /// run in compatibility mode (async `module.register()`); the JS
    /// preload picks the registration shape based on `process.versions.node`.
    const MIN_AUGMENTED: Self = Self::new(22, 15, 0);

    /// The 23.x line's own fast-path floor. `module.registerHooks` is a
    /// SEMVER-MINOR that shipped independently on two lines — 23.5.0 on the
    /// 23.x Current line (2024-12-19) and 22.15.0 on the 22.x LTS line
    /// (2025-04-23) — so version ordering alone puts 23.0.0–23.4.x above
    /// [`Self::MIN_AUGMENTED`] while they carry no sync hook API at all.
    /// A plain `>= 22.15.0` gate sent those releases down the `--require
    /// preload.cjs` fast path, whose unconditional `module.registerHooks(...)`
    /// threw `TypeError: module_.registerHooks is not a function` before any
    /// user code ran. Verified against real 23.0.0/23.3.0/23.4.0 (absent) and
    /// 23.5.0/23.6.0 (present), and against Node's own
    /// `doc/changelogs/CHANGELOG_V23.md` (nodejs/node#55698).
    const MIN_AUGMENTED_23: Self = Self::new(23, 5, 0);

    /// The compat tier's `module.register` shipped in 20.6.0 and was backported
    /// to 18.19.0, so 19.x and 20.0–20.5 sort above [`Self::MIN_SUPPORTED`]
    /// with no hook API at all: the `--import preload.mjs` path threw
    /// `module_.register is not a function` before any user code ran. Verified
    /// against real 19.3.0 (absent) and 20.10.0/21.0.0 (present).
    const REGISTER_GAP: (Self, Self) = (Self::new(19, 0, 0), Self::new(20, 6, 0));

    /// True if this Node version carries a hook API Nub can register with:
    /// at or above the hard floor, and outside [`Self::REGISTER_GAP`].
    pub(crate) fn is_supported(&self) -> bool {
        *self >= Self::MIN_SUPPORTED && !self.in_register_gap()
    }

    /// True for 19.x and 20.0–20.5, which predate `module.register`.
    pub(crate) fn in_register_gap(&self) -> bool {
        let (lo, hi) = &Self::REGISTER_GAP;
        self >= lo && self < hi
    }

    /// The fast-tier floor that governs THIS version's release line: 23.5.0 on
    /// the 23.x line, 22.15.0 everywhere else.
    ///
    /// Public because a caller that has to tell a user which Node to move to
    /// must name a version on the line they already target — suggesting 22.15.0
    /// to someone on 23.4 reads as a downgrade across a major. Deriving it here
    /// keeps the two-line band in ONE place, so no caller re-encodes it.
    pub fn fast_tier_floor_for_line(&self) -> Self {
        if self.major() == Self::MIN_AUGMENTED_23.major() {
            Self::MIN_AUGMENTED_23
        } else {
            Self::MIN_AUGMENTED
        }
    }

    /// Whether sync `module.registerHooks` exists — which is the entire
    /// meaning of the fast tier. Every downstream gate (which preload file
    /// is injected and on which flag, how user preloads and the preload
    /// chainer are routed, whether `nub compile` may emit its resolve-hook
    /// shim) keys on exactly that capability, so the band exclusion belongs
    /// here rather than at each call site.
    pub fn supports_augmentation(&self) -> bool {
        *self >= self.fast_tier_floor_for_line()
    }

    /// Classify the Node version into one of the three support tiers.
    ///
    /// - `FastPath` (>= 22.15.0, except 23.0.0–23.4.x): sync
    ///   `module.registerHooks()` in-thread.
    /// - `Compat`   (18.19.0 ..= 22.14.x, plus 23.0.0 ..= 23.4.x): async
    ///   `module.register()` loader worker.
    /// - `Unsupported` (< 18.19.0): no hook API capable of carrying the
    ///   Nub feature surface; the spawn path refuses.
    ///
    /// Source of truth for the support model: `internal/research/supported-node-versions.md`.
    /// Production gates on [`Self::is_supported`] / [`Self::supports_augmentation`]
    /// directly; this classifier exists so the tier-boundary tests read as the model.
    #[cfg(test)]
    fn tier(&self) -> SupportTier {
        if self.supports_augmentation() {
            SupportTier::FastPath
        } else if self.is_supported() {
            SupportTier::Compat
        } else {
            SupportTier::Unsupported
        }
    }

    /// Whether this concrete release satisfies a parsed Node target.
    ///
    /// Public within the `nub-core` API so the separately-linked compiled
    /// launcher can enforce the same range semantics as compile-time resolution.
    pub fn satisfies(&self, pin: &VersionPin) -> bool {
        match pin {
            // Prerelease included: `27.0.0-alpha.0.0.0` is neither `27.0.0` nor
            // another alpha, and a partial pin never takes a prerelease (nvm's
            // default).
            VersionPin::Exact(v) => self == v,
            VersionPin::MajorMinor(major, minor) => {
                self.0.pre.is_empty()
                    && self.0.major == *major as u64
                    && self.0.minor == *minor as u64
            }
            VersionPin::Major(major) => self.0.pre.is_empty() && self.0.major == *major as u64,
            VersionPin::Range(range) => range.matches(&self.0),
            // An alias (`latest`/`lts`/`lts/<codename>`/`rc/<major>`) can't be
            // satisfied by inspecting a concrete version — it must first resolve
            // to a concrete version against the dist index. Callers that handle
            // aliases do that resolution; the plain satisfies-check says no.
            VersionPin::Alias(_) => false,
        }
    }
}

/// The three Node-version support tiers. See [`NodeVersion::tier`].
///
/// Variants are exhaustive by design — adding a fourth tier should be
/// a deliberate change reviewed against the support-versions design
/// doc, not a quiet addition.
// @lat: [[architecture#Architecture#Two tiers]]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SupportTier {
    /// Node >= 22.15.0, excluding 23.0.0–23.4.x. Sync
    /// `module.registerHooks()` is available; hooks run in-thread with
    /// no IPC overhead.
    FastPath,
    /// Node 18.19.0 through 22.14.x, plus 23.0.0 through 23.4.x (the
    /// slice of the 23.x line that predates `registerHooks`). Only async
    /// `module.register()` is available; hooks run in a loader worker
    /// thread. Carries the non-silenceable compat-mode notice.
    Compat,
    /// Node < 18.19.0. No usable hook API; Nub refuses to spawn.
    Unsupported,
}

/// The whole version, prerelease included: it names the store directory and the
/// download URL, so `27.0.0-alpha.0.0.0` must never print as `27.0.0`.
impl fmt::Display for NodeVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for NodeVersion {
    type Err = VersionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().strip_prefix('v').unwrap_or(s.trim());
        let mut v = semver::Version::parse(s).map_err(|_| VersionParseError(s.to_string()))?;
        v.build = semver::BuildMetadata::EMPTY;
        Ok(Self(v))
    }
}

/// A version pin from `.nvmrc` / `.node-version` / `devEngines.runtime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionPin {
    Exact(NodeVersion),
    MajorMinor(u32, u32),
    Major(u32),
    /// A dist-tag alias resolved against nodejs.org's `index.json`: `latest` /
    /// `node`, `lts` / `lts/*`, `lts/<codename>`, or `rc/<major>`. Stored
    /// lowercased; resolution lives in `version_management::node_index`.
    Alias(String),
    /// A semver range (`>=20 <23`, `^20.11`, `~22.1.0`, `20.x`,
    /// `^18 || >=20`) from `package.json#devEngines.runtime` /
    /// `package.json#engines.node` — the `engines.node` grammar. Never produced
    /// by `FromStr` (pin files keep the nvm grammar); constructed via
    /// [`VersionPin::parse_allowing_ranges`]. Resolves to the newest published
    /// version satisfying it (`version_management::node_index::resolve_range`).
    Range(ToolRange),
}

impl VersionPin {
    /// Parse a `devEngines.runtime.version` / `engines.node` value: everything
    /// `FromStr` accepts (exact / major / major.minor / alias) plus semver
    /// ranges per the field's spec ("follows the `engines.node` format"), read
    /// as npm reads them ([`ToolRange`]). A spec npm rejects errors, and the
    /// caller warns and falls through to the next pin source. So does a blank one,
    /// npm's `*`: it asks for nothing, so it is no pin.
    pub(crate) fn parse_allowing_ranges(s: &str) -> Result<Self, VersionParseError> {
        s.parse::<VersionPin>().or_else(|_| {
            ToolRange::parse(s)
                .filter(|_| !s.trim().is_empty())
                .map(Self::Range)
                .ok_or_else(|| VersionParseError(s.trim().to_string()))
        })
    }
}

impl FromStr for VersionPin {
    type Err = VersionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let raw = s.trim();
        let lower = raw.to_ascii_lowercase();

        // Aliases are resolved later against the dist index (full support per
        // internal/runtime/node-version-management.md §"Aliases") — keep them as a pin
        // rather than rejecting, so `.nvmrc`/`.node-version` aliases aren't ignored.
        if lower == "latest"
            || lower == "node"
            || lower == "lts"
            || lower.starts_with("lts/")
            || lower.starts_with("rc/")
        {
            return Ok(Self::Alias(lower));
        }

        let s = raw.strip_prefix('v').unwrap_or(raw);

        // Exact first, so a prerelease's own dots (`27.0.0-alpha.0.0.0`) aren't
        // counted as version parts.
        if let Ok(v) = NodeVersion::from_str(s) {
            return Ok(Self::Exact(v));
        }
        let parts: Vec<&str> = s.split('.').collect();
        match parts.len() {
            1 => {
                let major = parts[0]
                    .parse()
                    .map_err(|_| VersionParseError(s.to_string()))?;
                Ok(Self::Major(major))
            }
            2 => {
                let major = parts[0]
                    .parse()
                    .map_err(|_| VersionParseError(s.to_string()))?;
                let minor = parts[1]
                    .parse()
                    .map_err(|_| VersionParseError(s.to_string()))?;
                Ok(Self::MajorMinor(major, minor))
            }
            _ => Err(VersionParseError(s.to_string())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VersionParseError(String);

impl fmt::Display for VersionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid Node version: '{}'", self.0)
    }
}

impl std::error::Error for VersionParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_full_version() {
        let v: NodeVersion = "v22.15.0".parse().unwrap();
        assert_eq!(v, NodeVersion::new(22, 15, 0));
    }

    #[test]
    fn parse_without_v_prefix() {
        let v: NodeVersion = "24.3.1".parse().unwrap();
        assert_eq!(v, NodeVersion::new(24, 3, 1));
    }

    #[test]
    fn build_metadata_is_no_part_of_a_version() {
        let v: NodeVersion = "22.15.0+build".parse().unwrap();
        assert_eq!(v, NodeVersion::new(22, 15, 0));
        assert_eq!(v.to_string(), "22.15.0");
    }

    #[test]
    fn version_ordering() {
        assert!(NodeVersion::new(22, 15, 0) < NodeVersion::new(23, 0, 0));
        assert!(NodeVersion::new(22, 14, 0) < NodeVersion::new(22, 15, 0));
        assert!(NodeVersion::new(22, 15, 0) < NodeVersion::new(22, 15, 1));
    }

    #[test]
    fn supports_augmentation() {
        assert!(NodeVersion::new(22, 15, 0).supports_augmentation());
        assert!(NodeVersion::new(24, 0, 0).supports_augmentation());
        assert!(!NodeVersion::new(22, 14, 0).supports_augmentation());
        assert!(!NodeVersion::new(20, 0, 0).supports_augmentation());
        // `registerHooks` reached 23.x only at 23.5.0, so the 23.0–23.4
        // slice sorts above the 22.x floor without having the API.
        assert!(!NodeVersion::new(23, 0, 0).supports_augmentation());
        assert!(NodeVersion::new(23, 5, 0).supports_augmentation());
    }

    #[test]
    fn is_supported_floor() {
        // 18.19.0 is the floor; anything below is hard-errored.
        assert!(NodeVersion::new(18, 19, 0).is_supported());
        assert!(NodeVersion::new(18, 19, 1).is_supported());
        assert!(NodeVersion::new(22, 14, 0).is_supported());
        assert!(NodeVersion::new(22, 15, 0).is_supported());
        assert!(NodeVersion::new(24, 0, 0).is_supported());
        assert!(!NodeVersion::new(18, 18, 99).is_supported());
        assert!(!NodeVersion::new(16, 10, 0).is_supported());
    }

    #[test]
    fn pin_exact() {
        let pin: VersionPin = "22.15.0".parse().unwrap();
        assert!(NodeVersion::new(22, 15, 0).satisfies(&pin));
        assert!(!NodeVersion::new(22, 15, 1).satisfies(&pin));
    }

    #[test]
    fn pin_major_minor() {
        let pin: VersionPin = "22.15".parse().unwrap();
        assert!(NodeVersion::new(22, 15, 0).satisfies(&pin));
        assert!(NodeVersion::new(22, 15, 3).satisfies(&pin));
        assert!(!NodeVersion::new(22, 16, 0).satisfies(&pin));
    }

    #[test]
    fn pin_major_only() {
        let pin: VersionPin = "22".parse().unwrap();
        assert!(NodeVersion::new(22, 0, 0).satisfies(&pin));
        assert!(NodeVersion::new(22, 99, 0).satisfies(&pin));
        assert!(!NodeVersion::new(23, 0, 0).satisfies(&pin));
    }

    #[test]
    fn display_version() {
        assert_eq!(NodeVersion::new(22, 15, 0).to_string(), "22.15.0");
    }

    #[test]
    fn aliases_parse_to_the_alias_variant() {
        // Aliases are now first-class pins (resolved later against the dist
        // index), not rejected. Stored lowercased.
        let parse = |s: &str| s.parse::<VersionPin>().unwrap();
        assert_eq!(parse("lts/iron"), VersionPin::Alias("lts/iron".into()));
        assert_eq!(parse("lts/Iron"), VersionPin::Alias("lts/iron".into()));
        assert_eq!(parse("lts"), VersionPin::Alias("lts".into()));
        assert_eq!(parse("latest"), VersionPin::Alias("latest".into()));
        assert_eq!(parse("node"), VersionPin::Alias("node".into()));
        assert_eq!(parse("rc/22"), VersionPin::Alias("rc/22".into()));
        // Numeric pins still parse numerically.
        assert_eq!(parse("22"), VersionPin::Major(22));
        assert_eq!(parse("22.13"), VersionPin::MajorMinor(22, 13));
        assert!(matches!(parse("22.13.0"), VersionPin::Exact(_)));
    }

    #[test]
    fn parse_allowing_ranges_covers_the_engines_grammar() {
        let p = |s: &str| VersionPin::parse_allowing_ranges(s).unwrap();
        // Exact / major shorthand still route to the concrete variants.
        assert_eq!(p("22.13.0"), VersionPin::Exact(NodeVersion::new(22, 13, 0)));
        assert_eq!(p("22"), VersionPin::Major(22));
        // node-semver space-separated comparators bridge to a working Range.
        let range = p(">=20 <23");
        assert!(matches!(range, VersionPin::Range(_)), "got {range:?}");
        assert!(NodeVersion::new(22, 14, 0).satisfies(&range));
        assert!(!NodeVersion::new(23, 0, 0).satisfies(&range));
        assert!(!NodeVersion::new(18, 19, 0).satisfies(&range));
        // Caret and x-wildcard forms (common devEngines spellings).
        let caret = p("^20.11");
        assert!(NodeVersion::new(20, 18, 1).satisfies(&caret));
        assert!(!NodeVersion::new(21, 0, 0).satisfies(&caret));
        let wild = p("20.x");
        assert!(NodeVersion::new(20, 18, 1).satisfies(&wild));
        assert!(!NodeVersion::new(22, 0, 0).satisfies(&wild));
        // Garbage errors — the caller falls through to the next pin source.
        assert!(VersionPin::parse_allowing_ranges("not-a-version").is_err());
    }

    /// Against npm's own answers, recorded by tests/reference-answers/record.mjs.
    #[test]
    fn a_range_pin_picks_the_versions_npm_does() {
        let recorded: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/reference-answers/semver.json"
        ))
        .unwrap();
        let versions: Vec<NodeVersion> = recorded["versions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|version| version.as_str().unwrap().parse().unwrap())
            .collect();
        for row in recorded["pins"].as_array().unwrap() {
            let spec = row[0].as_str().unwrap();
            let picked: Option<String> = VersionPin::parse_allowing_ranges(spec).ok().map(|pin| {
                let verdict =
                    |version: &NodeVersion| ['n', 'Y'][usize::from(version.satisfies(&pin))];
                versions.iter().map(verdict).collect()
            });
            assert_eq!(
                picked.as_deref(),
                row[1].as_str(),
                "{spec:?} at {versions:?}"
            );
        }
    }

    #[test]
    fn a_range_comparator_may_spell_its_version_with_a_v() {
        let p = |s: &str| VersionPin::parse_allowing_ranges(s).unwrap();
        let admits = |spec: &str, version: (u32, u32, u32)| {
            NodeVersion::new(version.0, version.1, version.2).satisfies(&p(spec))
        };
        // Each row is what node-semver answers for the same range.
        for (spec, in_range, out_of_range) in [
            (">=v20.0.0", (22, 3, 0), (18, 19, 0)),
            ("^v20", (20, 5, 0), (22, 3, 0)),
            ("~v20.1", (20, 1, 4), (20, 5, 0)),
            (">= v20", (22, 3, 0), (18, 19, 0)),
            (">=v20.0.0 <v23", (22, 3, 0), (23, 0, 0)),
            ("v20 - v22", (22, 3, 0), (23, 0, 0)),
            ("^v20 || >=v22.1", (22, 3, 0), (21, 0, 0)),
            ("v20.1 || 22", (20, 1, 4), (20, 5, 0)),
        ] {
            assert!(admits(spec, in_range), "{spec} admits {in_range:?}");
            assert!(
                !admits(spec, out_of_range),
                "{spec} excludes {out_of_range:?}"
            );
        }
        // node-semver takes a lowercase `v` only.
        assert!(VersionPin::parse_allowing_ranges(">=V20.0.0").is_err());
    }

    #[test]
    fn parse_allowing_ranges_handles_operator_space_or_alternatives_and_hyphen() {
        let p = |s: &str| VersionPin::parse_allowing_ranges(s).unwrap();
        // Operator-space form is legal node-semver (`>= 20`), not a parse failure.
        let spaced = p(">= 20");
        assert!(NodeVersion::new(22, 0, 0).satisfies(&spaced));
        assert!(!NodeVersion::new(18, 19, 0).satisfies(&spaced));
        // `||` alternatives: satisfied by ANY side, by neither gap version.
        let or = p("^18.19 || >=22");
        assert!(NodeVersion::new(18, 20, 0).satisfies(&or));
        assert!(NodeVersion::new(23, 1, 0).satisfies(&or));
        assert!(
            !NodeVersion::new(20, 11, 0).satisfies(&or),
            "20.x falls in the gap between ^18.19 and >=22"
        );
        // Hyphen ranges are inclusive on both ends.
        let hyphen = p("20.0.0 - 22.13.0");
        assert!(NodeVersion::new(20, 0, 0).satisfies(&hyphen));
        assert!(NodeVersion::new(22, 13, 0).satisfies(&hyphen));
        assert!(!NodeVersion::new(22, 14, 0).satisfies(&hyphen));
        // One bad alternative poisons the whole spec — never half-honor a range.
        assert!(VersionPin::parse_allowing_ranges(">=20 || nonsense").is_err());
        assert!(VersionPin::parse_allowing_ranges(">=").is_err());
    }

    #[test]
    fn bare_versions_inside_a_range_are_x_ranges_not_carets() {
        let p = |s: &str| VersionPin::parse_allowing_ranges(s).unwrap();
        let exact_or = p("20.11.0 || 22.1.0");
        assert!(NodeVersion::new(20, 11, 0).satisfies(&exact_or));
        assert!(NodeVersion::new(22, 1, 0).satisfies(&exact_or));
        assert!(
            !NodeVersion::new(20, 18, 0).satisfies(&exact_or),
            "node-semver reads a bare full version as exact"
        );
        let partial_or = p("20.11 || 22");
        assert!(NodeVersion::new(20, 11, 5).satisfies(&partial_or));
        assert!(NodeVersion::new(22, 5, 0).satisfies(&partial_or));
        assert!(
            !NodeVersion::new(20, 12, 0).satisfies(&partial_or),
            "node-semver reads `20.11` as 20.11.x"
        );
        let wild = p("20.11.x || 22");
        assert!(NodeVersion::new(20, 11, 5).satisfies(&wild));
        assert!(!NodeVersion::new(20, 12, 0).satisfies(&wild));
    }

    #[test]
    fn prerelease_version_parses_and_prints_whole() {
        let v: NodeVersion = "23.0.0-rc.1".parse().unwrap();
        assert_eq!(v.major(), 23);
        assert_eq!(
            v.to_string(),
            "23.0.0-rc.1",
            "names the download, never 23.0.0"
        );
        assert_eq!(
            "v27.0.0-alpha.0.0.0".parse::<VersionPin>().unwrap(),
            VersionPin::Exact("27.0.0-alpha.0.0.0".parse().unwrap())
        );
        assert!("22-foo".parse::<VersionPin>().is_err());
    }

    #[test]
    fn installed_prereleases_satisfy_only_their_exact_pin() {
        let alpha: NodeVersion = "27.0.0-alpha.0.0.0".parse().unwrap();
        let pin = VersionPin::Exact(alpha.clone());
        assert!(alpha.satisfies(&pin));
        assert!(
            !"27.0.0-alpha.0.0.1"
                .parse::<NodeVersion>()
                .unwrap()
                .satisfies(&pin)
        );
        assert!(!NodeVersion::new(27, 0, 0).satisfies(&pin));
        assert!(!alpha.satisfies(&VersionPin::Major(27)));
        assert!(!alpha.satisfies(&VersionPin::MajorMinor(27, 0)));
    }

    // ── Tier boundary cases ────────────────────────────────────────────
    // Each test pins one boundary of the three-tier model so a future
    // edit that moves the floor or fast-path line trips a clear failure.

    #[test]
    fn tier_18_18_is_unsupported() {
        // One patch below the hard floor (18.19.0) — must refuse.
        assert_eq!(
            NodeVersion::new(18, 18, 99).tier(),
            SupportTier::Unsupported
        );
        assert_eq!(NodeVersion::new(18, 18, 0).tier(), SupportTier::Unsupported);
    }

    #[test]
    fn tier_18_19_0_is_compat() {
        // Exact floor — the first version that runs at all.
        assert_eq!(NodeVersion::new(18, 19, 0).tier(), SupportTier::Compat);
    }

    #[test]
    fn tier_22_14_99_is_compat() {
        // One patch below the fast-path floor — still compat tier.
        assert_eq!(NodeVersion::new(22, 14, 99).tier(), SupportTier::Compat);
    }

    #[test]
    fn tier_22_15_0_is_fast_path() {
        // Exact fast-path floor — sync `registerHooks` becomes available.
        assert_eq!(NodeVersion::new(22, 15, 0).tier(), SupportTier::FastPath);
    }

    #[test]
    fn tier_24_x_is_fast_path() {
        // Modern Node — default user experience.
        assert_eq!(NodeVersion::new(24, 0, 0).tier(), SupportTier::FastPath);
        assert_eq!(NodeVersion::new(24, 14, 0).tier(), SupportTier::FastPath);
    }

    #[test]
    fn tier_23_0_through_23_4_is_compat() {
        // `module.registerHooks` reached the 23.x Current line at 23.5.0,
        // months AFTER these releases and before it reached 22.x at 22.15.0.
        // Sorting above the 22.x fast floor is not the same as having the API:
        // classifying this slice fast crashed the `--require` preload at
        // startup with `module_.registerHooks is not a function`.
        assert_eq!(NodeVersion::new(23, 0, 0).tier(), SupportTier::Compat);
        assert_eq!(NodeVersion::new(23, 4, 0).tier(), SupportTier::Compat);
        assert_eq!(NodeVersion::new(23, 4, 99).tier(), SupportTier::Compat);
    }

    #[test]
    fn tier_23_5_0_is_fast_path() {
        // Exact 23.x fast-path floor — the release that introduced
        // `module.registerHooks` on that line (nodejs/node#55698).
        assert_eq!(NodeVersion::new(23, 5, 0).tier(), SupportTier::FastPath);
        assert_eq!(NodeVersion::new(23, 11, 1).tier(), SupportTier::FastPath);
    }

    #[test]
    fn tier_19_x_and_20_0_through_20_5_are_unsupported() {
        // Above the 18.19 floor by version order, but `module.register` only
        // reached 20.x at 20.6.0 and never reached 19.x.
        assert_eq!(NodeVersion::new(19, 0, 0).tier(), SupportTier::Unsupported);
        assert_eq!(NodeVersion::new(19, 9, 0).tier(), SupportTier::Unsupported);
        assert_eq!(NodeVersion::new(20, 5, 1).tier(), SupportTier::Unsupported);
        assert_eq!(NodeVersion::new(20, 6, 0).tier(), SupportTier::Compat);
        assert_eq!(NodeVersion::new(21, 0, 0).tier(), SupportTier::Compat);
    }

    #[test]
    fn is_supported_false_for_18_18_x() {
        assert!(!NodeVersion::new(18, 18, 0).is_supported());
        assert!(!NodeVersion::new(18, 18, 99).is_supported());
    }

    #[test]
    fn is_supported_true_for_18_19_and_above() {
        assert!(NodeVersion::new(18, 19, 0).is_supported());
        assert!(NodeVersion::new(22, 14, 0).is_supported());
        assert!(NodeVersion::new(22, 15, 0).is_supported());
        assert!(NodeVersion::new(24, 14, 0).is_supported());
    }
}
