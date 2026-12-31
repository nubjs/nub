use super::source::with_name;
use crate::DepType;
use aube_util::overrides::OverrideMap;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize)]
pub(super) struct RawBunLockfile {
    #[serde(rename = "lockfileVersion")]
    pub(super) lockfile_version: u32,
    /// Bun takes a lockfile without one for 0 and records that. Reading it as 1
    /// would switch a workspace to Bun's isolated linker.
    #[serde(default, rename = "configVersion")]
    pub(super) config_version: u32,
    #[serde(default)]
    pub(super) workspaces: BTreeMap<String, RawBunWorkspace>,
    #[serde(default)]
    pub(super) packages: BTreeMap<String, Vec<serde_json::Value>>,
    /// bun 1.1+ top-level `overrides:` block.
    #[serde(default)]
    pub(super) overrides: BTreeMap<String, RawBunOverride>,
    /// bun 1.1+ top-level `patchedDependencies:` block. Map of
    /// `pkg@version` selector → relative patch file path.
    #[serde(default, rename = "patchedDependencies")]
    pub(super) patched_dependencies: serde_json::Map<String, serde_json::Value>,
    /// bun 1.1+ top-level `trustedDependencies:` — a package-name
    /// allowlist for lifecycle script execution.
    #[serde(default, rename = "trustedDependencies")]
    pub(super) trusted_dependencies: Option<Vec<String>>,
    /// bun 1.2+ unnamed catalog (`catalog: { foo: "^1.0.0" }`).
    /// Pairs with pnpm's `catalog:` in `pnpm-workspace.yaml`.
    #[serde(default)]
    pub(super) catalog: BTreeMap<String, String>,
    /// bun 1.2+ named catalogs (`catalogs: { evens: { foo: "^2" } }`).
    #[serde(default)]
    pub(super) catalogs: BTreeMap<String, BTreeMap<String, String>>,
    /// What the project's `packageExtensions` did, by `name@version`, from Bun 1.4.4 on. See
    /// [`crate::AppliedExtension`].
    #[serde(default, rename = "packageExtensions")]
    pub(super) package_extensions: serde_json::Value,
    /// Unknown top-level fields preserved verbatim so a future bun
    /// bump (or anything hand-authored we don't model) round-trips
    /// without getting silently stripped.
    #[serde(flatten)]
    pub(super) extra: BTreeMap<String, serde_json::Value>,
}

/// A row of `overrides`: the version of the package its key names or, from Bun 1.4
/// on, a group of rules. In a group `"."` is for the key itself and another name
/// for that dependency of it, as in npm's nested `overrides`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawBunOverride {
    Version(String),
    Group(BTreeMap<String, String>),
}

impl RawBunOverride {
    /// The rules of `rows`, a grouped one under the key `parent>name`.
    pub(super) fn rules(rows: BTreeMap<String, Self>) -> OverrideMap {
        let mut rules = OverrideMap::new();
        for (key, row) in rows {
            match row {
                Self::Version(version) => {
                    rules.insert(key, version);
                }
                Self::Group(group) => rules.extend(group.into_iter().map(|(name, version)| {
                    let key = match name.as_str() {
                        "." => key.clone(),
                        _ => format!("{key}>{name}"),
                    };
                    (key, version)
                })),
            }
        }
        rules
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawBunWorkspace {
    #[serde(default)]
    pub(super) dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) dev_dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) optional_dependencies: BTreeMap<String, String>,
    /// Unknown per-workspace fields (`name`, `version`, `bin`,
    /// `peerDependencies`, `optionalPeers`, and anything else bun
    /// adds in a future release) preserved verbatim. The writer's
    /// ws-extras fallback re-emits them so bun-authored workspace
    /// peer data round-trips even when the manifest isn't
    /// authoritative for the importer.
    #[serde(flatten)]
    pub(super) extra: BTreeMap<String, serde_json::Value>,
}

impl RawBunWorkspace {
    /// The dependencies bun links into the workspace's `node_modules`. A
    /// required peer is one of them, so leaving it out would break the imports
    /// of it. A peer in `optionalPeers` is not: bun links it only when some
    /// other dependency brings it, and then that one's specifier counts, or when it
    /// names a project, which the reader sees to. A peer
    /// that another section declares as well keeps that section's one row, and
    /// `LockfileGraph::required_peers` says that a production install has it too.
    pub(super) fn linked_dependencies(&self) -> Vec<(&str, &str, DepType)> {
        let mut linked = Vec::new();
        for (dependencies, dep_type) in [
            (&self.dependencies, DepType::Production),
            (&self.dev_dependencies, DepType::Dev),
            (&self.optional_dependencies, DepType::Optional),
        ] {
            linked.extend(
                dependencies
                    .iter()
                    .map(|(name, spec)| (name.as_str(), spec.as_str(), dep_type)),
            );
        }
        let declared = linked.len();
        for (name, spec, is_optional) in self.peers() {
            let is_declared = linked[..declared].iter().any(|(other, ..)| *other == name);
            if !is_declared && !is_optional {
                linked.push((name, spec, DepType::Production));
            }
        }
        linked
    }

    /// The workspace's own peers with their ranges, and whether each is optional.
    pub(super) fn peers(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        let list = |key| self.extra.get(key).and_then(serde_json::Value::as_array);
        let optional: Vec<&str> = (list("optionalPeers").into_iter().flatten())
            .filter_map(serde_json::Value::as_str)
            .collect();
        let peers = self.extra.get("peerDependencies");
        let peers = peers.and_then(serde_json::Value::as_object);
        peers.into_iter().flatten().map(move |(name, spec)| {
            let spec = spec.as_str().unwrap_or_default();
            (name.as_str(), spec, optional.contains(&name.as_str()))
        })
    }

    /// Whether bun installs `name` under the range `section` has for it, when
    /// others have one too: see [`crate::SectionPrecedence::Bun`].
    pub(super) fn installs_under(&self, name: &str, section: DepType) -> bool {
        let in_dev = self.dev_dependencies.contains_key(name);
        match section {
            DepType::Dev => true,
            DepType::Optional => !in_dev,
            DepType::Production => !in_dev && !self.optional_dependencies.contains_key(name),
        }
    }
}

/// Decoded view of one bun.lock package entry.
///
/// bun uses different tuple shapes depending on where the package came
/// from:
///   - Registry: `[ident, resolved_url, { meta }, "sha512-..."]`
///   - Git / github: `[ident, { meta }, "owner-repo-commit"]`
///   - Workspace / link / file: `[ident]` or `[ident, { meta }]`
///
/// We introspect by element type rather than position: the metadata
/// object is the sole `Object` in the array, and an integrity hash is
/// recognized by its `sha…-` prefix.
#[derive(Debug, Default)]
pub(super) struct BunEntry {
    pub(super) ident: String,
    pub(super) meta: RawBunMeta,
    pub(super) integrity: Option<String>,
    /// Registry tuple slot 1 — the resolved registry/tarball URL bun
    /// writes for an npm package installed from a non-default registry
    /// (`[ident, "<url>", {meta}, integrity]`). bun emits `""` for the
    /// default registry, so an empty slot means "default" and is
    /// dropped here. Only the registry shape carries a URL string
    /// *before* the meta object; a git/github entry's third element is
    /// the `owner-repo-sha` repo-tag, which sits *after* the meta object
    /// and must not be mistaken for a registry URL. Re-emitting this on
    /// round-trip is what keeps a scoped/private-registry bun.lock from
    /// silently re-routing to the default npm registry on the next
    /// resolve.
    pub(super) registry_url: Option<String>,
    /// See [`crate::LockedPackage::bun_git_tag`].
    pub(super) git_tag: Option<String>,
}

impl BunEntry {
    pub(super) fn from_array(key: &str, arr: &[serde_json::Value]) -> Result<Self, String> {
        let ident = arr
            .first()
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("package '{key}' has no ident string at position 0"))?;
        let ident = with_name(key, ident);

        let mut meta = RawBunMeta::default();
        let mut integrity: Option<String> = None;
        let mut registry_url: Option<String> = None;
        let mut git_tag: Option<String> = None;
        let mut seen_meta = false;
        for el in arr.iter().skip(1) {
            match el {
                serde_json::Value::Object(_) => {
                    meta = serde_json::from_value(el.clone()).unwrap_or_default();
                    seen_meta = true;
                }
                serde_json::Value::String(s) if is_integrity_hash(s) => {
                    integrity = Some(s.clone());
                }
                // The registry URL is the lone non-integrity string that
                // precedes the meta object (slot 1 of the npm tuple). A
                // git/github repo-tag is also a non-integrity string but
                // follows the meta object, so gate on `!seen_meta`. An
                // empty slot is bun's "default registry" marker — leave
                // it `None` so re-emit writes `""` exactly as bun does.
                serde_json::Value::String(s) if !seen_meta && !s.is_empty() => {
                    registry_url = Some(s.clone());
                }
                serde_json::Value::String(s) if seen_meta => git_tag = Some(s.clone()),
                _ => {}
            }
        }

        Ok(Self {
            ident,
            meta,
            integrity,
            registry_url,
            git_tag,
        })
    }
}

/// Recognize an SRI-style integrity hash (`<algo>-<base64>`).
///
/// The prefix check alone isn't enough: a github entry's trailing
/// `owner-repo-shortsha` could start with a literal `sha1`/`sha256`/etc.
/// if that's the owner name. A real SRI hash also has a fixed base64
/// body length for each algo, and base64 never uses `-`, so
/// `sha1-myrepo-abc123` fails both the length and charset checks.
pub(super) fn is_integrity_hash(s: &str) -> bool {
    let Some((algo, body)) = s.split_once('-') else {
        return false;
    };
    // Accept sha1 and md5 at the parser layer so bun lockfiles that
    // reference pre-2017 npm packages (whose `dist.integrity` is only
    // ever sha1) still round-trip without losing the hash. Downgrade
    // enforcement lives at verify time in `aube-store::verify_integrity`,
    // which already refuses anything but sha512 for content verification.
    let expected_len = match algo {
        "sha512" => 88,
        "sha384" => 64,
        "sha256" => 44,
        "sha1" => 28,
        "md5" => 24,
        _ => return false,
    };
    if body.len() != expected_len {
        return false;
    }
    body.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RawBunMeta {
    #[serde(default)]
    pub(super) dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) optional_dependencies: BTreeMap<String, String>,
    /// bun records peer declarations on the meta block in the same
    /// shape as `dependencies`. Keeping them typed lets the writer
    /// emit them back in bun's native field order; anything we don't
    /// have an explicit slot for drops through to `extra` below.
    #[serde(default)]
    pub(super) peer_dependencies: BTreeMap<String, String>,
    /// Compact list form of `peerDependenciesMeta[name].optional:
    /// true` — bun's preferred representation on per-entry meta.
    #[serde(default)]
    pub(super) optional_peers: Vec<String>,
    /// `bin:` map — bun records executables by name on each package's
    /// meta block (`{ "bin": { "semver": "bin/semver.js" } }`). Round-
    /// tripping it is what keeps `aube install --no-frozen-lockfile`
    /// from silently dropping the `bin:` line and drifting against
    /// bun's own output.
    #[serde(default)]
    pub(super) bin: serde_json::Value,
    /// Platform filters — bun writes arrays of `os` / `cpu` / `libc`
    /// entries on meta blocks for optional platform packages.
    #[serde(default, deserialize_with = "aube_util::string_or_seq")]
    pub(super) os: Vec<String>,
    #[serde(default, deserialize_with = "aube_util::string_or_seq")]
    pub(super) cpu: Vec<String>,
    #[serde(default, deserialize_with = "aube_util::string_or_seq")]
    pub(super) libc: Vec<String>,
    /// Unknown per-entry meta fields preserved for round-trip
    /// (`deprecated`, anything new bun adds). The reader takes out
    /// `hasInstallScript`, onto its typed field, and `bundled`
    /// ([`super::bundle`]).
    #[serde(flatten)]
    pub(super) extra: BTreeMap<String, serde_json::Value>,
}
