use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;

#[derive(Clone)]
pub(super) struct InstallPathInfo {
    pub(super) name: String,
    pub(super) dep_path: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawNpmLockfile {
    /// `Option` (not `u32`) because pre-2017 `npm-shrinkwrap.json` omits
    /// the field entirely — npm 3/4 wrote no `lockfileVersion`. The
    /// reader treats `None` as the legacy (nested-`dependencies`) format,
    /// the same as an explicit `lockfileVersion: 1`. A required `u32`
    /// here is what made an old shrinkwrap hard-fail at serde with
    /// `missing field lockfileVersion` before it could reach the
    /// version branch.
    #[serde(rename = "lockfileVersion", default)]
    pub(super) lockfile_version: Option<u32>,
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default, deserialize_with = "entries")]
    pub(super) packages: BTreeMap<String, RawNpmPackage>,
}

/// The entries by install path, a project's with all it says
/// ([`RawNpmPackage::as_recorded`]).
fn entries<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, RawNpmPackage>, D::Error> {
    struct Entries;
    impl<'de> Visitor<'de> for Entries {
        type Value = BTreeMap<String, RawNpmPackage>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of lockfile entries")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some(path) = map.next_key::<String>()? {
                let entry = if path.contains("node_modules/") {
                    map.next_value()?
                } else {
                    let recorded: serde_json::Map<_, _> = map.next_value()?;
                    let entry = RawNpmPackage::deserialize(&recorded).map_err(A::Error::custom)?;
                    RawNpmPackage {
                        as_recorded: Some(recorded),
                        ..entry
                    }
                };
                entries.insert(path, entry);
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_map(Entries)
}

/// Pre-npm-7 lockfile shape: `package-lock.json` `lockfileVersion 1`
/// (npm 5/6) and pre-2017 `npm-shrinkwrap.json` (no `lockfileVersion`).
/// Both encode the resolution as a recursively-nested `dependencies`
/// tree instead of the flat install-path-keyed `packages` map the
/// v2/v3 reader consumes — `read::lift_legacy_to_packages` walks this
/// into that flat form so the rest of the reader is unchanged.
#[derive(Debug, Deserialize)]
pub(super) struct RawNpmLegacyLockfile {
    #[serde(default)]
    pub(super) dependencies: BTreeMap<String, RawNpmLegacyDep>,
}

/// One entry in the legacy nested `dependencies` tree. npm hoists the
/// shared version to the top level and nests only the conflicting one,
/// so nesting depth here is the package's install path
/// (`node_modules/<a>/node_modules/<b>/…`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawNpmLegacyDep {
    /// A version, or the address of a package that isn't from a registry.
    #[serde(default)]
    pub(super) version: Option<String>,
    /// The tarball's URL, or `false` where npm 5 took the package out of its
    /// parent's tarball.
    #[serde(default)]
    pub(super) resolved: Option<serde_json::Value>,
    /// sha512 (npm 5.1+/6), sha1 (npm 5.0), or ABSENT (npm ≤4 / npm 3).
    /// aube's store verifies sha512, so a missing/sha1 hash is recovered
    /// at install time: a `None` integrity is filled from the streaming
    /// fetch's computed sha512 (`apply_computed_integrities`), and a
    /// sha1 is verified directly by the store (sha1 is in the SRI set
    /// `aube-store::integrity` accepts). Either way the install succeeds.
    #[serde(default)]
    pub(super) integrity: Option<String>,
    /// v1's single edge list (declared name → range). v1 predates the
    /// per-entry `optionalDependencies` split, so this lumps regular and
    /// optional deps, which the lift tells apart by `optional`. The reader
    /// uses it to seed forward-refs and preserve declared ranges.
    #[serde(default)]
    pub(super) requires: BTreeMap<String, String>,
    /// Every path to the entry has an optional dependency on it.
    #[serde(default)]
    pub(super) optional: bool,
    /// npm marks an entry shipped inside a parent tarball's
    /// `bundleDependencies`. Maps to `in_bundle`; fidelity-only.
    #[serde(default)]
    pub(super) bundled: bool,
    /// Nested (non-hoisted) deps. Their install path is this entry's
    /// path plus `/node_modules/<name>`.
    #[serde(default)]
    pub(super) dependencies: BTreeMap<String, RawNpmLegacyDep>,
    // `from` (npm-internal spec string) and `dev` are intentionally not
    // captured: `from` is recoverable from name+version, and only the root
    // has dev dependencies, whose sections come from its manifest. See
    // `lift_legacy_to_packages`.
}

impl RawNpmLegacyDep {
    pub(super) fn is_bundled(&self) -> bool {
        self.bundled || self.resolved == Some(serde_json::Value::Bool(false))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawNpmPackage {
    /// The whole entry of a project: the root, a member or a linked folder. `None`
    /// for an entry that was lifted from an older format.
    #[serde(skip)]
    pub(super) as_recorded: Option<serde_json::Map<String, serde_json::Value>>,
    /// npm emits this field only when the entry is an npm-alias
    /// (`"h3-v2": "npm:h3@..."` resolves to `node_modules/h3-v2` with
    /// `name: "h3"`). For non-aliased packages the name is recoverable
    /// from the install path and npm omits the field. We use the
    /// presence of this field — combined with inequality against the
    /// install-path segment — to detect aliases.
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) version: Option<String>,
    #[serde(default)]
    pub(super) integrity: Option<String>,
    /// Full registry tarball URL npm wrote when it locked this entry.
    /// We capture it so aliased packages (whose registry name differs
    /// from the install-path-derived name used to key the graph) don't
    /// need to re-derive the URL from the registry base — and so we
    /// can round-trip `resolved:` faithfully when we write back.
    #[serde(default)]
    pub(super) resolved: Option<String>,
    /// On the root's entry, from npm 12 on: see [`crate::NpmHeader`].
    #[serde(default)]
    pub(super) package_extensions_hash: Option<String>,
    /// See [`crate::AppliedExtension`].
    #[serde(default)]
    pub(super) package_extensions_applied: Option<serde_json::Value>,
    /// See [`crate::NpmPatch`].
    #[serde(default)]
    pub(super) patched: Option<serde_json::Value>,
    /// `resolved` is known to be an archive's own address and not a registry's,
    /// which only an entry of a `lockfileVersion: 1` file says.
    #[serde(skip)]
    pub(super) remote_tarball: bool,
    /// [`RawNpmLegacyDep::optional`]. Later formats have `optional_dependencies`.
    #[serde(skip)]
    pub(super) optional: bool,
    #[serde(default)]
    pub(super) link: bool,
    /// As npm copied it from the package's manifest. On the root entry it
    /// is what lets the reader tell a member apart from a local directory
    /// dependency — the two are otherwise identical in shape.
    #[serde(default)]
    pub(super) workspaces: Option<serde_json::Value>,
    /// With `workspaces`, the [`aube_manifest::NpmOnly`] keys.
    #[serde(default)]
    pub(super) accept_dependencies: Option<serde_json::Value>,
    #[serde(default)]
    pub(super) dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) dev_dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) optional_dependencies: BTreeMap<String, String>,
    /// npm v7+ records `peerDependencies` verbatim on each package
    /// entry (pulled straight from the package's own `package.json`
    /// at lockfile-write time). The flat npm layout relies on peers
    /// being auto-installed into *some* ancestor `node_modules/` so
    /// Node's upward walk finds them, but aube's isolated layout
    /// wants them as explicit siblings — without this field, the
    /// resolver's peer-context pass has nothing to work with on the
    /// lockfile-driven install path and peers silently go missing
    /// from `.aube/<dep_path>/node_modules/`.
    #[serde(default)]
    pub(super) peer_dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) peer_dependencies_meta: BTreeMap<String, RawNpmPeerDepMeta>,
    /// As npm wrote them, which is as the package declares them: a bare
    /// `"os": "darwin"` stays a string through a rewrite.
    #[serde(default)]
    pub(super) os: aube_manifest::Platform,
    #[serde(default)]
    pub(super) cpu: aube_manifest::Platform,
    #[serde(default)]
    pub(super) libc: aube_manifest::Platform,
    /// Captured verbatim for round-trip, whatever its shape: npm copies a
    /// legacy array (`ansi-html-community@0.0.8` ships
    /// `"engines": ["node >= 0.8.0"]`) into the lockfile as declared.
    #[serde(default)]
    pub(super) engines: aube_manifest::Engines,
    #[serde(default)]
    pub(super) bin: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) license: aube_manifest::License,
    #[serde(default)]
    pub(super) funding: aube_manifest::Funding,
    /// npm writes `hasInstallScript: true` on every package whose
    /// manifest declares an `install` / `preinstall` / `postinstall`
    /// script (or whose registry packument carried the flag). Captured
    /// verbatim so a parse → re-emit cycle doesn't drop it. npm only
    /// ever writes the field when `true`, so a missing key reads as
    /// `false` and the writer skips it — matching npm exactly.
    #[serde(default)]
    pub(super) has_install_script: bool,
    /// npm writes `hasShrinkwrap: true` on a package that ships its own
    /// `npm-shrinkwrap.json`. Rare in modern packages but part of npm's
    /// canonical per-package key set; preserved verbatim for round-trip.
    #[serde(default)]
    pub(super) has_shrinkwrap: bool,
    /// npm writes `inBundle: true` on a package that ships *inside*
    /// another package's tarball (its parent's `bundleDependencies`).
    /// npm records it so the installer doesn't try to fetch the entry
    /// from the registry. Preserved verbatim; the install path keys off
    /// the parent's `bundled_dependencies`, so this is round-trip
    /// fidelity only.
    #[serde(default)]
    pub(super) in_bundle: bool,
    /// npm writes `extraneous: true` on a copy nothing requires, in a
    /// lockfile it built from nothing. No install creates it, and the next
    /// rewrite drops it.
    #[serde(default)]
    pub(super) extraneous: bool,
    /// npm copies the registry's deprecation message onto the locked
    /// entry (`deprecated: "<message>"`) so a later install can warn
    /// without re-hitting the registry. Verbatim round-trip.
    #[serde(default)]
    pub(super) deprecated: Option<String>,
    /// npm writes `bundleDependencies: ["name", …]` on a package that
    /// declares bundled deps. Already parsed at the manifest layer, but
    /// the lockfile reader needs to capture it too so a parse → re-emit
    /// cycle preserves the field on the package entry. npm tolerates the
    /// legacy `bundledDependencies` spelling on read; it always writes
    /// the `bundleDependencies` spelling, so we normalize to that on
    /// emit.
    #[serde(default, alias = "bundledDependencies")]
    pub(super) bundle_dependencies: Vec<String>,
}

/// `peerDependenciesMeta` value — only `optional` is meaningful to
/// us today (matches pnpm's model). Other fields that might appear
/// (`description`, etc.) are preserved only as far as serde's
/// `deny_unknown_fields` stays off.
#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct RawNpmPeerDepMeta {
    #[serde(default)]
    pub(super) optional: bool,
}
