use crate::{DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use super::raw::RawNpmLockfile;

#[derive(Debug, Serialize)]
struct WriteNpmLockfile<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(rename = "lockfileVersion")]
    lockfile_version: u32,
    requires: bool,
    #[serde(serialize_with = "serialize_in_npm_order")]
    packages: BTreeMap<String, WriteNpmPackage<'a>>,
}

/// A map in npm's key order. `json-stringify-nice` sorts every object's keys
/// with `localeCompare('en')`, which puts `string_decoder` before
/// `string-width`, where a `BTreeMap`'s byte order puts it after.
struct NpmOrder<'m, K, V>(&'m BTreeMap<K, V>);

impl<K: AsRef<str> + Serialize, V: Serialize> Serialize for NpmOrder<'_, K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entries: Vec<_> = self.0.iter().collect();
        entries.sort_by(|(a, _), (b, _)| npm_key_order(a.as_ref(), b.as_ref()));
        serializer.collect_map(entries)
    }
}

/// `json-stringify-nice`'s key comparator, given npm's `swKeyOrder`: the
/// preferred keys first in list order, every other key by
/// `localeCompare('en')`. It applies at every depth of the document.
fn npm_key_order(a: &str, b: &str) -> std::cmp::Ordering {
    const PREFERRED: [&str; 8] = [
        "name",
        "version",
        "lockfileVersion",
        "resolved",
        "integrity",
        "requires",
        "packages",
        "dependencies",
    ];
    let rank = |key| PREFERRED.iter().position(|preferred| *preferred == key);
    match (rank(a), rank(b)) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => aube_util::pkg::locale_compare(a, b),
    }
}

/// A value npm copies from a `package.json` as declared (`engines`,
/// `funding`), written as `json-stringify-nice` writes it: in every nested
/// object, the keys holding a scalar or an array before those holding an
/// object, each group in [`npm_key_order`].
struct NpmJson<'v>(&'v serde_json::Value);

impl Serialize for NpmJson<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            serde_json::Value::Array(items) => serializer.collect_seq(items.iter().map(NpmJson)),
            serde_json::Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|(a, a_value), (b, b_value)| {
                    a_value
                        .is_object()
                        .cmp(&b_value.is_object())
                        .then_with(|| npm_key_order(a, b))
                });
                serializer.collect_map(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, NpmJson(value))),
                )
            }
            scalar => scalar.serialize(serializer),
        }
    }
}

fn serialize_in_npm_order<S: serde::Serializer, K: AsRef<str> + Serialize, V: Serialize>(
    map: &BTreeMap<K, V>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    NpmOrder(map).serialize(serializer)
}

// The fields a `packages` entry can carry. Their order here is irrelevant:
// npm's writer (`@npmcli/arborist` → `json-stringify-nice`) emits every
// object's keys with one comparator — the keys holding a non-object (a JSON
// array counts as one) before those holding an object, each group in
// [`npm_key_order`] — so `os` and `engines` land by their value's type, and
// the serializer sorts this entry's keys the same way.
#[derive(Debug, Default)]
struct WriteNpmPackage<'a> {
    name: Option<&'a str>,
    version: Option<&'a str>,
    resolved: Option<String>,
    integrity: Option<&'a str>,
    /// As npm records it ([`aube_manifest::License`]): a list of licenses
    /// stays a list.
    license: Option<Cow<'a, serde_json::Value>>,
    dependencies: BTreeMap<&'a str, &'a str>,
    dev_dependencies: BTreeMap<&'a str, &'a str>,
    optional_dependencies: BTreeMap<&'a str, &'a str>,
    peer_dependencies: BTreeMap<&'a str, &'a str>,
    /// Paired with `peer_dependencies` above. Required for round-trip
    /// parity: the `optional` bit gates `hoist_auto_installed_peers` and
    /// `detect_unmet_peers` — dropping it on write-back would silently
    /// re-flag every optional peer as required on the next install.
    peer_dependencies_meta: BTreeMap<&'a str, WriteNpmPeerDepMeta>,
    bin: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    engines: Option<&'a serde_json::Value>,
    /// `os`, `cpu` and `libc` as the package declares them: npm keeps
    /// `"os": "linux"` a string.
    os: Option<serde_json::Value>,
    cpu: Option<serde_json::Value>,
    libc: Option<serde_json::Value>,
    /// As npm records it ([`aube_manifest::Funding`]).
    funding: Option<Cow<'a, serde_json::Value>>,
    /// `workspaces` and `acceptDependencies` as declared. npm copies a
    /// root's `workspaces` VERBATIM (an array stays an array and bun's
    /// object form an object, measured npm 11.19.0), and a registry
    /// package's too (`eslint@10`, `npm`).
    npm_only: Cow<'a, aube_manifest::NpmOnly>,
    link: bool,
    dev: bool,
    optional: bool,
    /// npm `peer: true` — every path from the root to this package
    /// crosses a peer edge, i.e. it is installed only because something
    /// declares it as a peer. Recomputed from reachability like `dev` and
    /// `optional`, over the peer edges the reader records by placement
    /// and the peer pass merges into `dependencies`.
    peer: bool,
    /// npm `bundleDependencies: ["name", …]`. Round-trip fidelity for
    /// packages declaring bundled deps.
    bundle_dependencies: Vec<&'a str>,
    /// npm `deprecated: "<message>"` — the registry deprecation message.
    deprecated: Option<&'a str>,
    /// npm `hasInstallScript: true` — present iff the package has an
    /// install/preinstall/postinstall script. npm only writes it when
    /// `true`, so the writer skips it when `false`.
    has_install_script: bool,
    /// npm `hasShrinkwrap: true` — present iff the package ships its own
    /// `npm-shrinkwrap.json`.
    has_shrinkwrap: bool,
    /// npm `inBundle: true` — present iff the package ships inside
    /// another package's tarball.
    in_bundle: bool,
    /// npm v3 `devOptional: true`: no pure-production path exists, but
    /// neither `dev` nor `optional` holds on every path, as when one path
    /// is dev and another optional. Emitting `dev` and `optional` there
    /// would make `--omit=dev` (or `--omit=optional`) drop a package the
    /// other path still needs.
    dev_optional: bool,
    /// A bundled package's entry ([`crate::BundledPackage`]), its flags
    /// added; written as it stands in place of every field above.
    bundled: Option<serde_json::Value>,
}

/// One key's value in a [`WriteNpmPackage`], as npm writes it.
enum EntryValue<'e> {
    Text(&'e str),
    True,
    Json(&'e serde_json::Value),
    Names(&'e [&'e str]),
    Ranges(&'e BTreeMap<&'e str, &'e str>),
    Bins(&'e BTreeMap<Cow<'e, str>, Cow<'e, str>>),
    PeerMeta(&'e BTreeMap<&'e str, WriteNpmPeerDepMeta>),
}

impl EntryValue<'_> {
    /// `json-stringify-nice` writes keys holding an object last.
    fn is_object(&self) -> bool {
        match self {
            Self::Text(_) | Self::True | Self::Names(_) => false,
            Self::Json(value) => value.is_object(),
            Self::Ranges(_) | Self::Bins(_) | Self::PeerMeta(_) => true,
        }
    }
}

impl Serialize for EntryValue<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => text.serialize(serializer),
            Self::True => true.serialize(serializer),
            Self::Json(value) => NpmJson(value).serialize(serializer),
            Self::Names(names) => names.serialize(serializer),
            Self::Ranges(ranges) => NpmOrder(*ranges).serialize(serializer),
            Self::Bins(bins) => NpmOrder(*bins).serialize(serializer),
            Self::PeerMeta(meta) => NpmOrder(*meta).serialize(serializer),
        }
    }
}

impl Serialize for WriteNpmPackage<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Exhaustive, so a field added to the entry cannot go unwritten.
        let Self {
            name,
            version,
            resolved,
            integrity,
            license,
            dependencies,
            dev_dependencies,
            optional_dependencies,
            peer_dependencies,
            peer_dependencies_meta,
            bin,
            engines,
            os,
            cpu,
            libc,
            funding,
            npm_only,
            link,
            dev,
            optional,
            peer,
            bundle_dependencies,
            deprecated,
            has_install_script,
            has_shrinkwrap,
            in_bundle,
            dev_optional,
            bundled,
        } = self;
        if let Some(entry) = bundled {
            return NpmJson(entry).serialize(serializer);
        }
        use EntryValue::{Bins, Json, Names, PeerMeta, Ranges, Text, True};
        let texts = [
            ("name", *name),
            ("version", *version),
            ("resolved", resolved.as_deref()),
            ("integrity", *integrity),
            ("deprecated", *deprecated),
        ];
        let flags = [
            ("link", *link),
            ("dev", *dev),
            ("optional", *optional),
            ("devOptional", *dev_optional),
            ("peer", *peer),
            ("hasInstallScript", *has_install_script),
            ("hasShrinkwrap", *has_shrinkwrap),
            ("inBundle", *in_bundle),
        ];
        let declared = [
            ("license", license.as_deref()),
            ("engines", *engines),
            ("os", os.as_ref()),
            ("cpu", cpu.as_ref()),
            ("libc", libc.as_ref()),
            ("funding", funding.as_deref()),
        ];
        let ranges = [
            ("dependencies", dependencies),
            ("devDependencies", dev_dependencies),
            ("optionalDependencies", optional_dependencies),
            ("peerDependencies", peer_dependencies),
        ];
        let mut entry: Vec<(&str, EntryValue<'_>)> = Vec::with_capacity(16);
        entry.extend(
            texts
                .into_iter()
                .filter_map(|(key, text)| Some((key, Text(text?)))),
        );
        entry.extend(
            flags
                .into_iter()
                .filter(|(_, set)| *set)
                .map(|(key, _)| (key, True)),
        );
        entry.extend(
            declared
                .into_iter()
                .chain(npm_only.iter().map(|(key, value)| (key, Some(value))))
                .filter_map(|(key, value)| Some((key, Json(value?)))),
        );
        entry.extend(
            ranges
                .into_iter()
                .filter(|(_, ranges)| !ranges.is_empty())
                .map(|(key, ranges)| (key, Ranges(ranges))),
        );
        if !bundle_dependencies.is_empty() {
            entry.push(("bundleDependencies", Names(bundle_dependencies)));
        }
        if !bin.is_empty() {
            entry.push(("bin", Bins(bin)));
        }
        if !peer_dependencies_meta.is_empty() {
            entry.push(("peerDependenciesMeta", PeerMeta(peer_dependencies_meta)));
        }
        entry.sort_by(|(a, a_value), (b, b_value)| {
            a_value
                .is_object()
                .cmp(&b_value.is_object())
                .then_with(|| npm_key_order(a, b))
        });
        serializer.collect_map(entry)
    }
}

/// Arborist's `pkgMetaKeys` (`shrinkwrap.js`), the fields npm copies from
/// a package's manifest into its entry — `version`, `dependencies`,
/// `peerDependencies`, `peerDependenciesMeta`, `optionalDependencies`,
/// `bundleDependencies`, `acceptDependencies`, `funding`, `engines`, `os`,
/// `cpu`, `libc`, `_integrity`, `license`, `hasInstallScript`, `bin`,
/// `deprecated` and `workspaces` — less those an entry takes from its place
/// in the graph: `version`, `_integrity` and the dependency sections. Each
/// source of an entry names every field ([`PkgMeta::registry`],
/// [`PkgMeta::manifest`]) and the entry takes every one, so a key cannot
/// reach one kind of entry and miss another.
struct PkgMeta<'a> {
    peer_dependencies: BTreeMap<&'a str, &'a str>,
    peer_dependencies_meta: BTreeMap<&'a str, WriteNpmPeerDepMeta>,
    npm_only: Cow<'a, aube_manifest::NpmOnly>,
    funding: Option<Cow<'a, serde_json::Value>>,
    engines: Option<&'a serde_json::Value>,
    os: Option<serde_json::Value>,
    cpu: Option<serde_json::Value>,
    libc: Option<serde_json::Value>,
    license: Option<Cow<'a, serde_json::Value>>,
    has_install_script: bool,
    bin: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    deprecated: Option<&'a str>,
}

impl<'a> PkgMeta<'a> {
    /// A registry package's, as the resolver or a lockfile recorded them.
    fn registry(pkg: &'a LockedPackage) -> Self {
        PkgMeta {
            // As declared: the `*` the resolver lists for a peer named only
            // in `peerDependenciesMeta` (`debug`'s `supports-color`) is
            // pnpm's, not npm's.
            peer_dependencies: pkg
                .peer_dependencies
                .iter()
                .filter(|(peer, _)| !pkg.meta_only_peers.contains(*peer))
                .map(|(peer, range)| (peer.as_str(), range.as_str()))
                .collect(),
            peer_dependencies_meta: pkg
                .peer_dependencies_meta
                .iter()
                .map(|(peer, meta)| {
                    (
                        peer.as_str(),
                        WriteNpmPeerDepMeta {
                            optional: Some(meta.optional),
                        },
                    )
                })
                .collect(),
            npm_only: Cow::Borrowed(&pkg.npm_only),
            funding: pkg.funding.declared().map(Cow::Borrowed),
            engines: pkg.engines.declared(),
            os: pkg.os.declared().map(Cow::into_owned),
            cpu: pkg.cpu.declared().map(Cow::into_owned),
            libc: pkg.libc.declared().map(Cow::into_owned),
            license: pkg.license.declared().map(Cow::Borrowed),
            has_install_script: pkg.has_install_script,
            bin: npm_bin(pkg.bin.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
            deprecated: pkg.deprecated.as_deref(),
        }
    }

    /// A package npm reads from disk (the root, a workspace member, a
    /// `file:` directory, a package inside a tarball), as its
    /// `package.json` declares them (measured, npm 11.20.0).
    fn manifest(manifest: &'a aube_manifest::PackageJson) -> Self {
        use serde_json::Value;
        let extra = |key: &str| manifest.extra.get(key);
        let bin = match extra("bin") {
            Some(Value::Object(entries)) => npm_bin(
                entries
                    .iter()
                    .filter_map(|(name, path)| Some((name.as_str(), path.as_str()?))),
            ),
            Some(Value::String(path)) => {
                npm_bin(manifest.name.as_deref().map(|name| (name, path.as_str())))
            }
            _ => BTreeMap::new(),
        };
        let platform = |key: &str| {
            extra(key)
                .cloned()
                .and_then(aube_manifest::declared::recorded)
        };
        // Arborist's `Node.hasInstallScript`.
        let has_install_script = extra("hasInstallScript").is_some_and(|v| v == &Value::Bool(true))
            || ["install", "preinstall", "postinstall"]
                .iter()
                .any(|script| manifest.scripts.get(*script).is_some_and(|s| !s.is_empty()));
        let peer_dependencies_meta = extra("peerDependenciesMeta")
            .and_then(Value::as_object)
            .map(|meta| {
                meta.iter()
                    .map(|(peer, meta)| {
                        let optional = meta.get("optional").and_then(Value::as_bool);
                        (peer.as_str(), WriteNpmPeerDepMeta { optional })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // `workspaces` is the one key the manifest parses into a field.
        let workspaces = manifest
            .workspaces
            .as_ref()
            .and_then(|workspaces| serde_json::to_value(workspaces).ok());
        let npm_only = aube_manifest::NpmOnly::from_manifest(|key| match key {
            "workspaces" => workspaces.as_ref(),
            key => extra(key),
        });
        PkgMeta {
            peer_dependencies: borrow_map(&manifest.peer_dependencies),
            peer_dependencies_meta,
            npm_only: Cow::Owned(npm_only),
            funding: aube_manifest::Funding::from_declared(extra("funding"))
                .declared()
                .cloned()
                .map(Cow::Owned),
            engines: manifest.engines.declared(),
            os: platform("os"),
            cpu: platform("cpu"),
            libc: platform("libc"),
            license: aube_manifest::License::from_declared(extra("license"))
                .declared()
                .cloned()
                .map(Cow::Owned),
            has_install_script,
            bin,
            deprecated: extra("deprecated")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        }
    }
}

impl<'a> From<PkgMeta<'a>> for WriteNpmPackage<'a> {
    fn from(meta: PkgMeta<'a>) -> Self {
        let PkgMeta {
            peer_dependencies,
            peer_dependencies_meta,
            npm_only,
            funding,
            engines,
            os,
            cpu,
            libc,
            license,
            has_install_script,
            bin,
            deprecated,
        } = meta;
        WriteNpmPackage {
            peer_dependencies,
            peer_dependencies_meta,
            npm_only,
            funding,
            engines,
            os,
            cpu,
            libc,
            license,
            has_install_script,
            bin,
            deprecated,
            ..Default::default()
        }
    }
}

/// What npm copies into the entry of a package it reads from a directory
/// (the root, a workspace member, a `file:` directory) from that
/// `package.json`, all three alike ([`PkgMeta::manifest`]); each caller
/// fills the dependency sections from the graph. Root and member
/// `bundleDependencies` are not written yet.
fn manifest_metadata(manifest: &aube_manifest::PackageJson) -> WriteNpmPackage<'_> {
    PkgMeta::manifest(manifest).into()
}

/// npm's entry for a package it finds inside a bundling package's tarball,
/// whose `package.json` sits in the directory `folder` names: what it copies
/// from any `package.json` it reads from disk ([`manifest_metadata`]), the
/// dependency sections as declared, and the package's name where it differs
/// from the folder's (Arborist `Shrinkwrap.metaFromNode`). The `_resolved`
/// and `_integrity` an older npm stamped into the file are dropped with
/// every other `_` field when npm reads it, so the entry has neither.
pub(super) fn bundled_entry(
    folder: &str,
    manifest: &aube_manifest::PackageJson,
) -> serde_json::Map<String, serde_json::Value> {
    let entry = WriteNpmPackage {
        name: manifest.name.as_deref().filter(|name| *name != folder),
        version: manifest.version.as_deref(),
        dependencies: manifest
            .dependencies
            .iter()
            .filter(|(name, _)| !manifest.optional_dependencies.contains_key(*name))
            .map(|(name, range)| (name.as_str(), range.as_str()))
            .collect(),
        optional_dependencies: borrow_map(&manifest.optional_dependencies),
        bundle_dependencies: manifest
            .bundled_dependencies
            .as_ref()
            .map(|bundled| bundled.names(&manifest.dependencies))
            .unwrap_or_default(),
        ..manifest_metadata(manifest)
    };
    match serde_json::to_value(&entry) {
        Ok(serde_json::Value::Object(entry)) => entry,
        _ => serde_json::Map::new(),
    }
}

/// A `peerDependenciesMeta` entry. npm copies the declared object, so a
/// registry package's `{"optional": false}` keeps its `optional`; the
/// typed model cannot tell that from `{}`, which no published package
/// declares, so a registry entry always writes it.
#[derive(Debug, Serialize, Default)]
struct WriteNpmPeerDepMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    optional: Option<bool>,
}

/// Serialize a [`LockfileGraph`] as a `package-lock.json` v3 file.
///
/// The graph is flat (one entry per `name@version`, peer contexts
/// collapsed to a single `(name, version)` identity) and npm wants a
/// hoist + nest layout, so we rebuild it here. Algorithm:
///
/// 1. Place each root direct dep at `node_modules/<name>` — these are
///    the "hoisted" versions.
/// 2. BFS from each placed node: for every child dep, walk up the
///    ancestor chain looking for a matching entry. If an ancestor
///    already carries the right version, the child resolves through
///    nested-resolution and needs no entry of its own. Otherwise,
///    hoist to root if the root slot is free or already matches; if
///    the root is occupied by a different version, nest directly
///    under the current node.
/// 3. Continue until the queue drains. Cycles terminate because each
///    install_path is placed at most once.
///
/// Lossy areas (documented so callers know what to expect):
///  - Peer-contextualized variants of the same `name@version` collapse
///    to one entry. npm's layout can't represent per-context peers.
///  - Registry `resolved` tarball URLs are emitted when they were
///    present in the parsed graph. Graphs synthesized without
///    `tarball_url` fall back to npm's tolerated no-`resolved` form.
///  - Git, remote-tarball and `file:` tarball sources emit their pinned
///    `resolved:`. A linked directory (a workspace member, or a `file:`
///    directory inside the project) is emitted as an importer entry plus
///    a `node_modules/<name>` link record; any other directory as the
///    link pair alone, its entry copied from its `package.json` when one
///    can be read.
pub fn write(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<(), Error> {
    // Key packages by `name@version` (ignore peer-context suffix) so
    // lookups from parent deps resolve to one canonical entry even if
    // the graph has several contextualized variants.
    let mut canonical = crate::build_canonical_map(graph);
    // npm writes these as ordinary package entries with a `resolved:` of their
    // own, a `file:` tarball included, so they join the hoisted tree under
    // their dep path.
    for pkg in graph.packages.values().filter(|pkg| {
        matches!(
            pkg.local_source,
            Some(LocalSource::Git(_) | LocalSource::RemoteTarball(_) | LocalSource::Tarball(_))
        )
    }) {
        canonical
            .entry(super::canonical_key_from_dep_path(&pkg.dep_path))
            .or_insert(pkg);
    }

    // Resolve each workspace member's identity (name/version/peers).
    // A `LocalSource::Link` package exists only when the graph was
    // *read* from an npm lockfile (the reader synthesizes it from the
    // `node_modules/<name>: {link:true}` pair). On a fresh resolve from
    // package.json there is no such package, so recover the member's
    // name/version/peers from its own `package.json` on disk — the same
    // best-effort disk read the pnpm and bun writers use. Without this
    // fallback every member importer + its child deps were dropped and
    // `npm ci` rejected the lockfile with `Missing: <member> from lock
    // file`.
    // Pre-read every member's `package.json` once, up front, so the
    // borrowed name/version/peer strings live as long as `packages`
    // (the `WriteNpmPackage` arena borrows them). Only read for importers
    // without a `LocalSource::Link` package — i.e. a fresh resolve.
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let member_manifests: BTreeMap<&str, aube_manifest::PackageJson> = graph
        .importers
        .keys()
        .filter(|p| p.as_str() != ".")
        .map(|p| {
            let m =
                aube_manifest::PackageJson::from_path(&project_dir.join(p).join("package.json"))
                    .unwrap_or_default();
            (p.as_str(), m)
        })
        .collect();
    // The importers `file:` dependencies link to, which npm writes as
    // linked directories rather than members. A member another one names
    // by `file:` stays a member.
    let member_patterns = manifest
        .workspaces
        .as_ref()
        .map(|workspaces| workspaces.patterns().to_vec())
        .unwrap_or_default();
    let file_links: BTreeSet<&str> = graph
        .file_link_importers()
        .into_iter()
        .filter(|path| {
            member_patterns.is_empty()
                || !aube_workspace::matches_member_patterns(path, &member_patterns)
        })
        .collect();
    let links = LinkEntries::new(graph, path, project_dir, &file_links);

    // A required peer the root or a member declares, and nothing else
    // provides, is entered on its importer as a production direct dep —
    // the shape the resolver seeds under auto-install-peers, and the one
    // the freshness check compares the manifest against. npm flags such a
    // provider `peer: true` all the same: no dependency edge reaches it.
    // Recognized by its shape — a production direct dep whose specifier is
    // the importer's declared peer range and that no dependency section
    // declares — since `DirectDep` carries no provenance.
    let synthesized_peer = |importer_path: &str, dep: &DirectDep| -> bool {
        if dep.dep_type != DepType::Production {
            return false;
        }
        let (peer_range, declared) = if importer_path == "." {
            (
                manifest.peer_dependencies.get(&dep.name),
                manifest.dependencies.contains_key(&dep.name)
                    || manifest.dev_dependencies.contains_key(&dep.name)
                    || manifest.optional_dependencies.contains_key(&dep.name),
            )
        } else if let Some(pkg) = workspace_package_for_importer(graph, importer_path) {
            (
                pkg.peer_dependencies.get(&dep.name),
                pkg.declared_dependencies.contains_key(&dep.name)
                    || pkg.optional_dependencies.contains_key(&dep.name),
            )
        } else if let Some(m) = member_manifests.get(importer_path) {
            (
                m.peer_dependencies.get(&dep.name),
                m.dependencies.contains_key(&dep.name)
                    || m.dev_dependencies.contains_key(&dep.name)
                    || m.optional_dependencies.contains_key(&dep.name),
            )
        } else {
            return false;
        };
        !declared && peer_range.is_some_and(|range| dep.specifier.as_deref() == Some(range))
    };

    // Compute reachability for dev/optional flags, matching npm's
    // path-based semantics: a package is `dev: true` iff *every* path
    // from the root crosses a dev edge, `optional: true` iff every
    // path crosses an optional edge (a root `optionalDependencies`
    // entry or any package's `optionalDependencies` edge). Both are
    // answered by complement: a package escapes the flag iff it stays
    // reachable when the BFS refuses to cross edges of that type.
    let roots = graph.importers.get(".").cloned().unwrap_or_default();
    let reach = |excluded: &[DepType]| {
        let roots: Vec<DirectDep> = reached_direct_deps(graph, &file_links, excluded)
            .into_iter()
            .cloned()
            .collect();
        reachable_without(&canonical, &roots, excluded, true)
    };
    let any_reach = reach(&[]);
    let non_dev_reach = reach(&[DepType::Dev]);
    let non_opt_reach = reach(&[DepType::Optional]);
    let prod_reach = reach(&[DepType::Dev, DepType::Optional]);
    // `peer: true` is the fourth flag: a package no path reaches without
    // crossing a peer edge — an importer's own synthesized peer included.
    let declared_roots: Vec<DirectDep> = graph
        .importers
        .iter()
        .flat_map(|(importer_path, deps)| {
            deps.iter()
                .filter(move |dep| !synthesized_peer(importer_path, dep))
                .cloned()
        })
        .collect();
    let non_peer_reach = reachable_without(&canonical, &declared_roots, &[], false);

    // Build a hoist/nest tree keyed by a sequence of "node_modules"
    // path segments — e.g. `["foo"]` for `node_modules/foo`,
    // `["foo", "bar"]` for `node_modules/foo/node_modules/bar`. Shared
    // with bun (which renders the same segment list as `foo/bar`).
    let mut root_tree_roots = non_link_roots(graph, &roots);
    let preferred_roots = preferred_root_placements(path, &canonical);
    // npm hoists a workspace member's dependency to the root `node_modules`
    // when nothing conflicts and keeps it there on a later install. The
    // preferred placements above are gated on reachability from the tree's
    // roots, which a member-only dep never is, so one the existing file
    // hoisted joins the roots at that version: the rewrite then keeps npm's
    // placement instead of nesting the dep, and its subtree, under the
    // member. A fresh write, with no file to prefer, still nests.
    // The root's own links hold their names at the root, and so does each
    // member, linked there under its own name whether or not the root
    // declares it: npm places a package of the same name under whatever
    // depends on it instead.
    let root_links: BTreeSet<String> = roots
        .iter()
        .map(|dep| dep.name.as_str())
        .chain(
            graph
                .importers
                .keys()
                .filter(|path| path.as_str() != "." && !file_links.contains(path.as_str()))
                .filter_map(|path| importer_name(graph, &member_manifests, path)),
        )
        .filter(|name| !root_tree_roots.iter().any(|placed| placed.name == *name))
        .map(str::to_string)
        .collect();
    let mut root_names: BTreeSet<String> = root_tree_roots
        .iter()
        .map(|dep| dep.name.clone())
        .chain(root_links.iter().cloned())
        .collect();
    for (_, importer_roots) in graph.importers.iter().filter(|(p, _)| *p != ".") {
        for dep in non_link_roots(graph, importer_roots) {
            let key = super::canonical_key_from_dep_path(&dep.dep_path);
            if preferred_roots.get(&dep.name) == Some(&key) && root_names.insert(dep.name.clone()) {
                root_tree_roots.push(dep);
            }
        }
    }
    // npm hoists a `file:` directory's dependencies to the root as it does
    // the root's own, on a fresh write too: they resolve from there through
    // the directory's real path. Nesting them under the directory is not
    // equivalent, since `npm ci` installs nothing listed under a directory
    // linked from inside another linked one (`dep/leaf/node_modules`). A name
    // the root already holds at another version, or held in the existing
    // file, stays with the directory. npm takes the directories in the order
    // it reaches them, so one found sooner keeps a name it links from the
    // packages of those found later, though not from the root's own: its tree
    // places those first.
    for importer in file_link_discovery_order(graph, &file_links) {
        for dep in &graph.importers[importer] {
            if is_npm_link(graph, dep) {
                root_names.insert(dep.name.clone());
                continue;
            }
            let key = super::canonical_key_from_dep_path(&dep.dep_path);
            if preferred_roots
                .get(&dep.name)
                .is_some_and(|held| *held != key)
            {
                continue;
            }
            if root_names.insert(dep.name.clone()) {
                root_tree_roots.push(dep.clone());
            }
        }
    }
    let tree = super::build_hoist_tree_reserving(
        &canonical,
        &root_tree_roots,
        Some(&preferred_roots),
        &root_links,
    );
    // For the npm writer, re-key the tree by install_path strings.
    let mut placed: BTreeMap<String, String> = tree
        .into_iter()
        .map(|(segs, key)| (super::segments_to_install_path(&segs), key))
        .collect();

    // Build the JSON structure.
    let root_key = ""; // npm's root importer install path.

    let mut packages: BTreeMap<String, WriteNpmPackage> = BTreeMap::new();

    // Root importer entry — mirrors the manifest's dep fields, plus what npm
    // copies across from the project's own `package.json`.
    packages.insert(
        root_key.to_string(),
        WriteNpmPackage {
            name: manifest.name.as_deref(),
            version: manifest.version.as_deref(),
            dependencies: npm_dependencies(manifest),
            dev_dependencies: borrow_map(&manifest.dev_dependencies),
            optional_dependencies: borrow_map(&manifest.optional_dependencies),
            ..manifest_metadata(manifest)
        },
    );

    // `file:` local directory deps (`npm install file:../foo`)
    // surface in npm's lockfile as a pair, exactly like workspace links:
    // a `<path>: { name, version }` package entry keyed by the on-disk
    // path, plus a `node_modules/<name>: { resolved: "<path>", link: true }`
    // record. The hoist-tree pass below never places these — its roots key
    // off `name@version` while a local dep's dep_path is `name@file+<hash>`,
    // so the canonical-map lookup misses and the package would otherwise be
    // dropped entirely. `npm ci` then rejects the lockfile with
    // `Missing: <name>@<version> from lock file`. Emit the pair here.
    //
    // The root importer's own local deps always take the root slot, so
    // they need no reservation set; the members' do, and theirs is built
    // below once the member identities are known.
    emit_file_dep_links(
        graph,
        &links,
        &roots,
        ".",
        &Default::default(),
        &mut packages,
    );
    // The root's links to the members and `file:` directories it installs are
    // written with them below; record them now, so a link of the same name
    // from elsewhere sees the root slot taken whichever is written first.
    for dep in &roots {
        if let Some(target) = graph.link_importer(dep)
            && target != "."
        {
            packages.insert(
                format!("node_modules/{}", dep.name),
                WriteNpmPackage {
                    resolved: Some(target.to_string()),
                    link: true,
                    ..Default::default()
                },
            );
        }
    }

    // Every name that will end up owning a root `node_modules/<name>`
    // entry, gathered before the member loop writes anything: each
    // top-level hoist placement, and each workspace member, which the
    // loop links at the root. A member's local link consults this to
    // decide root-vs-nested, because both of those passes serialize
    // AFTER it and would otherwise overwrite the link — leaving the dep
    // with orphaned metadata and no link node anywhere.
    //
    // Read off `placed` rather than recomputed from the root importer's
    // direct deps: `placed` IS the hoist tree's own answer to what lands
    // at the top level, so a TRANSITIVE that hoists there is covered by
    // construction. Enumerating direct deps missed exactly those — root
    // depending on `outer`, which pulls `shared@2`, alongside a member's
    // `shared = file:../local`, silently dropped the member's link. The
    // loop below grows `placed`, but only with `<importer>/node_modules/…`
    // keys, so reading it here already sees the whole top level.
    //
    // Member names come from the same two sources the loop itself uses: a
    // `LocalSource::Link` package when the graph was READ from a
    // lockfile, and the on-disk manifest when it was freshly resolved.
    // Consulting only the former missed every member on a fresh resolve,
    // which is the common case.
    let root_claimed: BTreeSet<String> = placed
        .keys()
        .filter_map(|install_path| install_path.strip_prefix("node_modules/"))
        .filter(|name| !name.contains("/node_modules/"))
        .map(str::to_string)
        .chain(
            graph
                .importers
                .keys()
                .filter(|p| p.as_str() != ".")
                .filter_map(|p| importer_name(graph, &member_manifests, p))
                .map(str::to_string),
        )
        .collect();

    // The names workspace members link under at the root, with their paths:
    // a link of the same name to anything else leaves the root to them.
    let member_links: BTreeMap<&str, &str> = graph
        .importers
        .keys()
        .filter(|path| path.as_str() != "." && !file_links.contains(path.as_str()))
        .filter_map(|path| {
            importer_name(graph, &member_manifests, path).map(|name| (name, path.as_str()))
        })
        .collect();

    // Links to the root itself, from a member or from the root: npm writes
    // their records with an empty `resolved`, the root's own entry being the
    // target.
    for key in importer_link_paths(graph, ".", "", &placed, &member_links, &packages) {
        packages.insert(
            key,
            WriteNpmPackage {
                resolved: Some(String::new()),
                link: true,
                ..Default::default()
            },
        );
    }

    // A `file:` directory linked from inside another one moves what it can
    // into the outermost, once every link is written, since a link can hold
    // or shadow the name it would move under.
    let mut hoists = Vec::new();
    for (importer_path, importer_roots) in graph.importers.iter().filter(|(path, _)| *path != ".") {
        let linked = workspace_package_for_importer(graph, importer_path);
        let disk_manifest = member_manifests.get(importer_path.as_str());
        let Some(member_name) = importer_name(graph, &member_manifests, importer_path) else {
            // No identity anywhere (no link package, no/anonymous
            // manifest on disk) — can't emit a coherent member entry.
            continue;
        };
        let member_version = linked
            .map(|p| p.version.as_str())
            .or(disk_manifest.and_then(|m| m.version.as_deref()));
        let peer_dependencies: BTreeMap<&str, &str> = match (linked, disk_manifest) {
            (Some(p), _) => p
                .peer_dependencies
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect(),
            (None, Some(m)) => m
                .peer_dependencies
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect(),
            (None, None) => BTreeMap::new(),
        };

        let (mut dependencies, dev_dependencies, optional_dependencies) =
            dep_sections_from_direct_deps(importer_roots);
        // The member's synthesized peer is listed under `peerDependencies`
        // only, as npm writes it.
        dependencies.retain(|name, _| {
            !importer_roots
                .iter()
                .any(|dep| dep.name == *name && synthesized_peer(importer_path, dep))
        });
        // npm names a member entry only when the package name differs from
        // the directory's basename (`packages/browsers` → `@puppeteer/browsers`
        // carries one, `packages/puppeteer` does not), measured on real
        // lockfiles; always writing it churns every plainly named member.
        let dir_name = importer_path.rsplit('/').next().unwrap_or(importer_path);
        let entry = if file_links.contains(importer_path.as_str()) {
            // A `file:` directory's entry is npm's for a linked directory,
            // copied from its `package.json` and flagged by what reaches it.
            WriteNpmPackage {
                dependencies,
                dev_dependencies,
                optional_dependencies,
                ..links.entry(importer_path, member_name, member_version, disk_manifest)
            }
        } else {
            WriteNpmPackage {
                name: (member_name != dir_name).then_some(member_name),
                version: member_version,
                dependencies,
                dev_dependencies,
                optional_dependencies,
                peer_dependencies,
                ..disk_manifest.map(manifest_metadata).unwrap_or_default()
            }
        };
        packages.insert(importer_path.clone(), entry);
        // A member always links at the root under its own name, and a
        // `file:` directory does not. Either is linked as well wherever an
        // edge to it resolves, under the name that edge gives it.
        let mut link_keys = importer_link_paths(
            graph,
            importer_path,
            importer_path,
            &placed,
            &member_links,
            &packages,
        );
        if !file_links.contains(importer_path.as_str()) {
            link_keys.insert(format!("node_modules/{member_name}"));
        }
        for key in link_keys {
            packages.insert(
                key,
                WriteNpmPackage {
                    resolved: Some(importer_path.clone()),
                    link: true,
                    ..Default::default()
                },
            );
        }

        emit_file_dep_links(
            graph,
            &links,
            importer_roots,
            importer_path,
            &root_claimed,
            &mut packages,
        );

        // A dependency the root holds at the same version went there with its
        // subtree. Building this tree from it as well placed its transitives
        // under the importer, where one the root holds at another version
        // shadowed what a directory linked inside this one resolves.
        let workspace_tree_roots: Vec<DirectDep> = non_link_roots(graph, importer_roots)
            .into_iter()
            .filter(|dep| {
                placed.get(&format!("node_modules/{}", dep.name))
                    != Some(&super::canonical_key_from_dep_path(&dep.dep_path))
            })
            .collect();
        let workspace_tree = super::build_hoist_tree(&canonical, &workspace_tree_roots, None);
        // Skip subtrees whose top-level segment is already hoisted to
        // `node_modules/<name>` at the same canonical version: Node's
        // upward `node_modules` walk from `<importer>/...` resolves to
        // the root copy, so the workspace-nested entries are dead
        // weight. npm's writer omits them, and emitting them produces
        // round-trip diffs vs npm-generated lockfiles.
        let redundant_tops: BTreeSet<String> = workspace_tree
            .iter()
            .filter(|(segs, key)| {
                segs.len() == 1
                    && placed
                        .get(&format!("node_modules/{}", segs[0]))
                        .is_some_and(|root_key| root_key == *key)
            })
            .map(|(segs, _)| segs[0].clone())
            .collect();
        let mut tops = BTreeSet::new();
        for (segs, canonical_key) in workspace_tree {
            if redundant_tops.contains(&segs[0]) {
                continue;
            }
            if segs.len() == 1 {
                tops.insert(segs[0].clone());
            }
            let install_path =
                format!("{importer_path}/{}", super::segments_to_install_path(&segs));
            placed.entry(install_path).or_insert(canonical_key);
        }
        if file_links.contains(importer_path.as_str())
            && let Some(host) = graph
                .importers
                .keys()
                .filter(|other| {
                    other.as_str() != "." && importer_path.starts_with(&format!("{other}/"))
                })
                .min_by_key(|other| other.len())
        {
            hoists.push((importer_path, host, tops));
        }
    }
    let links: BTreeMap<String, String> = packages
        .iter()
        .filter(|(_, entry)| entry.link)
        .map(|(path, entry)| {
            let resolved = entry.resolved.as_deref().unwrap_or_default();
            (path.clone(), format!("link:{resolved}"))
        })
        .collect();
    for (importer, host, tops) in hoists {
        hoist_into_host(&mut placed, &links, graph, &canonical, importer, host, tops);
    }

    let mut bundles: Vec<(String, serde_json::Value)> = Vec::new();
    for (install_path, canonical_key) in &placed {
        let Some(pkg) = canonical.get(canonical_key).copied() else {
            continue;
        };
        // Re-serialize pkg.dependencies as `name → version` (strip
        // peer suffixes so npm's parser sees plain version ranges).
        // npm's format wants semver ranges here in theory, but since
        // we only have exact resolved versions, emit those — real
        // npm does the same thing for nested packages.
        //
        // Filter out deps whose canonical key isn't in the map.
        // These are typically platform-filtered optional deps or
        // ignoredOptionalDependencies — the resolver has already
        // dropped them from `canonical`, so emitting them here
        // would produce a `dependencies` entry referencing a
        // package with no matching `packages` record. `npm ci`
        // treats that as a corrupt lockfile, and `npm install`
        // would refetch the dropped package. Matches the bun and
        // yarn writers, which filter the same way.
        // A peer that reached `dependencies` as a graph edge — recorded by
        // placement in the npm reader's second pass, or merged by the peer
        // pass — is not a declared dependency: npm lists it under
        // `peerDependencies` only, so it is emitted there and nowhere else,
        // an optional one included. A name a package declares in both
        // sections keeps both.
        let placed_peer = |n: &str| -> bool {
            pkg.peer_dependencies.contains_key(n) && !pkg.declared_dependencies.contains_key(n)
        };
        let optional_deps: BTreeMap<&str, &str> = pkg
            .optional_dependencies
            .iter()
            .filter(|(n, value)| {
                !placed_peer(n) && canonical.contains_key(&super::child_canonical_key(n, value))
            })
            .map(|(n, value)| {
                // Prefer the declared range from the package's own
                // manifest (what npm itself writes) over the resolved
                // pin. Falls back to the pin for entries where the
                // source lockfile didn't carry declared ranges (e.g.
                // pnpm → npm conversion).
                let rendered = pkg
                    .declared_dependencies
                    .get(n)
                    .map(String::as_str)
                    .unwrap_or_else(|| super::dep_value_as_version(n, value));
                (n.as_str(), rendered)
            })
            .collect();
        let mut deps: BTreeMap<&str, &str> = pkg
            .dependencies
            .iter()
            .filter(|(n, value)| {
                !pkg.optional_dependencies.contains_key(*n)
                    && !placed_peer(n)
                    && canonical.contains_key(&super::child_canonical_key(n, value))
            })
            .map(|(n, value)| {
                let rendered = pkg
                    .declared_dependencies
                    .get(n)
                    .map(String::as_str)
                    .unwrap_or_else(|| super::dep_value_as_version(n, value));
                (n.as_str(), rendered)
            })
            .collect();
        // A bundled dependency is met by the copy the tarball ships, which
        // no edge reaches; npm lists it as declared all the same.
        for name in &pkg.bundled_dependencies {
            if let Some(range) = pkg.declared_dependencies.get(name)
                && !optional_deps.contains_key(name.as_str())
            {
                deps.entry(name.as_str()).or_insert(range.as_str());
            }
        }

        // npm v3 flag semantics, from arborist's calc-dep-flags and
        // shrinkwrap writer:
        //   a production path exists     → no flag
        //   every path crosses dev       → `dev: true`
        //   every path crosses optional  → `optional: true`
        //   both of the above            → `dev: true` and `optional: true`
        //   no production path, neither  → `devOptional: true`
        // An optional dep of a dev dep takes both flags, and npm ci relies
        // on `optional` to skip a platform-mismatched package: `devOptional`
        // there fails with EBADPLATFORM. `devOptional` is only for a package
        // that one path needs as dev and another as optional, which neither
        // omit may drop.
        // Unreachable entries (canonical-key mismatches, hand-built
        // graphs) stay unflagged rather than collapsing into
        // `devOptional` vacuously.
        let is_reachable = any_reach.contains(canonical_key);
        let dev = is_reachable && !non_dev_reach.contains(canonical_key);
        let optional = is_reachable && !non_opt_reach.contains(canonical_key);
        let peer = is_reachable && !non_peer_reach.contains(canonical_key);
        let dev_optional = is_reachable && !prod_reach.contains(canonical_key) && !dev && !optional;

        // Aliased deps (`"h3-v2": "npm:h3@..."` in package.json)
        // round-trip as `node_modules/h3-v2` with an explicit
        // `name: "h3"`, and every registry package gets a
        // `resolved:` line — what npm itself writes. JSR packages
        // are just the degenerate case where the URL can't be
        // reconstructed from name+version alone. The URL is
        // populated on the LockedPackage by the resolver (from the
        // packument's `dist.tarball`) or carried through from a
        // prior parse of the same npm lockfile.
        let alias_name = pkg.alias_of.as_deref();
        let resolved = super::source::npm_resolved_field(pkg);

        packages.insert(
            install_path.clone(),
            WriteNpmPackage {
                name: alias_name,
                version: Some(pkg.version.as_str()),
                resolved,
                integrity: pkg.integrity.as_deref(),
                dependencies: deps,
                optional_dependencies: optional_deps,
                dev,
                optional,
                peer,
                dev_optional,
                bundle_dependencies: pkg
                    .bundled_dependencies
                    .iter()
                    .map(String::as_str)
                    .collect(),
                has_shrinkwrap: pkg.has_shrinkwrap,
                in_bundle: pkg.in_bundle,
                ..PkgMeta::registry(pkg).into()
            },
        );

        // The bundle sits below its bundler with its bundler's flags, and
        // `optional` too where only optional edges inside the bundle reach
        // it.
        let optional_within = super::bundle::optional_within(pkg);
        for (bundled, optional_within) in pkg.bundled_packages.iter().zip(optional_within) {
            let optional = optional || is_reachable && optional_within;
            let production = prod_reach.contains(canonical_key) && !optional_within;
            let mut entry = bundled.entry.clone();
            for (flag, set) in [
                ("dev", dev),
                (
                    "devOptional",
                    is_reachable && !production && !dev && !optional,
                ),
                ("inBundle", true),
                ("optional", optional),
                ("peer", peer),
            ] {
                if set {
                    entry.insert(flag.to_string(), serde_json::Value::Bool(true));
                }
            }
            bundles.push((
                format!("{install_path}/node_modules/{}", bundled.path),
                serde_json::Value::Object(entry),
            ));
        }
    }
    // After every placement, which a shipped copy overrides.
    for (install_path, entry) in bundles {
        packages.insert(
            install_path,
            WriteNpmPackage {
                bundled: Some(entry),
                ..Default::default()
            },
        );
    }

    let doc = WriteNpmLockfile {
        name: manifest.name.as_deref(),
        version: manifest.version.as_deref(),
        lockfile_version: 3,
        requires: true,
        packages,
    };

    let mut body =
        serde_json::to_string_pretty(&doc).map_err(|e| Error::parse(path, e.to_string()))?;
    // npm writes a trailing newline; match it so diffs stay clean.
    body.push('\n');
    crate::atomic_write_lockfile(path, body.as_bytes())?;
    Ok(())
}

/// Read npm's existing top-level install choices before replacing the file.
/// This is best-effort: new destinations and malformed files have no layout
/// preference, while the caller's normal parse path remains responsible for
/// surfacing errors from an existing project lockfile.
fn preferred_root_placements(
    path: &Path,
    canonical: &BTreeMap<String, &LockedPackage>,
) -> BTreeMap<String, String> {
    let Ok(content) = crate::read_lockfile(path) else {
        return BTreeMap::new();
    };
    let Ok(raw) = crate::parse_json::<RawNpmLockfile>(path, content) else {
        return BTreeMap::new();
    };
    let mut preferred = BTreeMap::new();
    for (install_path, entry) in raw.packages {
        if entry.link {
            continue;
        }
        let Some(rest) = install_path.strip_prefix("node_modules/") else {
            continue;
        };
        if rest.contains("/node_modules/") {
            continue;
        }
        let Some(name) = super::layout::package_name_from_install_path(&install_path) else {
            continue;
        };
        let Some(version) = entry.version else {
            continue;
        };
        let key = format!("{name}@{version}");
        if canonical.contains_key(&key) {
            preferred.insert(name, key);
        }
    }
    preferred
}

/// The entry npm writes under a linked directory's path. It carries the
/// directory's own `name` only where that differs from the directory's
/// basename, and npm's `dev` / `optional` / `devOptional` flags, which follow
/// the edges that reach the directory: an importer's devDependencies reach
/// it as dev, at any depth, since npm installs a linked directory's dev
/// dependencies too.
struct LinkEntries {
    /// Linked directories that are no importer, which still get their
    /// manifest's sections on their entry, as npm records them.
    manifests: BTreeMap<String, aube_manifest::PackageJson>,
    /// The names each directory is linked under.
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// Whether a lockfile is being written from nothing.
    fresh: bool,
    any: BTreeSet<String>,
    non_dev: BTreeSet<String>,
    non_optional: BTreeSet<String>,
    production: BTreeSet<String>,
}

impl LinkEntries {
    fn new(
        graph: &LockfileGraph,
        lockfile: &Path,
        project_dir: &Path,
        file_links: &BTreeSet<&str>,
    ) -> Self {
        let manifests = graph
            .packages
            .values()
            .filter_map(|pkg| match &pkg.local_source {
                Some(local @ (LocalSource::Link(_) | LocalSource::Directory(_))) => {
                    Some(npm_file_dep_path(&local.path_posix()))
                }
                _ => None,
            })
            .filter(|path| !graph.importers.contains_key(path))
            .filter_map(|path| {
                let manifest = aube_manifest::PackageJson::from_path(
                    &project_dir.join(&path).join("package.json"),
                )
                .ok()?;
                Some((path, manifest))
            })
            .collect();
        let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for dep in graph.importers.values().flatten() {
            if let Some(local @ (LocalSource::Link(_) | LocalSource::Directory(_))) = graph
                .packages
                .get(&dep.dep_path)
                .and_then(|pkg| pkg.local_source.as_ref())
            {
                aliases
                    .entry(npm_file_dep_path(&local.path_posix()))
                    .or_default()
                    .insert(dep.name.clone());
            }
        }
        let fresh = !lockfile.exists();
        let reach = |excluded: &[DepType]| -> BTreeSet<String> {
            reached_direct_deps(graph, file_links, excluded)
                .into_iter()
                .filter_map(
                    |dep| match graph.packages.get(&dep.dep_path)?.local_source {
                        Some(ref local @ (LocalSource::Link(_) | LocalSource::Directory(_))) => {
                            Some(npm_file_dep_path(&local.path_posix()))
                        }
                        _ => None,
                    },
                )
                .collect()
        };
        Self {
            manifests,
            aliases,
            fresh,
            any: reach(&[]),
            non_dev: reach(&[DepType::Dev]),
            non_optional: reach(&[DepType::Optional]),
            production: reach(&[DepType::Dev, DepType::Optional]),
        }
    }

    /// `(dev, optional, devOptional)` for the directory at `path`.
    fn flags(&self, path: &str) -> (bool, bool, bool) {
        if !self.any.contains(path) {
            return (false, false, false);
        }
        let dev = !self.non_dev.contains(path);
        let optional = !self.non_optional.contains(path);
        let dev_optional = !self.production.contains(path) && !dev && !optional;
        (dev, optional, dev_optional)
    }

    fn entry<'a>(
        &'a self,
        path: &str,
        name: &'a str,
        version: Option<&'a str>,
        manifest: Option<&'a aube_manifest::PackageJson>,
    ) -> WriteNpmPackage<'a> {
        let name = manifest.and_then(|m| m.name.as_deref()).unwrap_or(name);
        let dir_name = path.rsplit('/').next().unwrap_or(path);
        // npm names the entry when the package goes by another name than its
        // directory. Building a lockfile from nothing, it also does when a link
        // to the directory uses another name, and drops that on its next write.
        let renamed = name != dir_name
            || self.fresh
                && self
                    .aliases
                    .get(path)
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias != name));
        let (dev, optional, dev_optional) = self.flags(path);
        WriteNpmPackage {
            name: renamed.then_some(name),
            version,
            dev,
            optional,
            dev_optional,
            ..manifest.map(manifest_metadata).unwrap_or_default()
        }
    }
}

/// The direct dependencies npm counts as reached from the root without
/// crossing an edge of the `excluded` types. A member's are roots of their
/// own. A `file:` directory's are reached only through an edge that reaches
/// the directory, so a directory only a devDependency reaches makes its own
/// dependencies dev too, as npm flags them.
fn reached_direct_deps<'g>(
    graph: &'g LockfileGraph,
    file_links: &BTreeSet<&'g str>,
    excluded: &[DepType],
) -> Vec<&'g DirectDep> {
    let mut queue: Vec<&str> = graph
        .importers
        .keys()
        .map(String::as_str)
        .filter(|path| !file_links.contains(path))
        .collect();
    let mut seen: BTreeSet<&str> = queue.iter().copied().collect();
    let mut reached = Vec::new();
    while let Some(importer) = queue.pop() {
        for dep in graph.importers.get(importer).into_iter().flatten() {
            if excluded.contains(&dep.dep_type) {
                continue;
            }
            reached.push(dep);
            if let Some(target) = graph.link_importer(dep)
                && file_links.contains(target)
                && seen.insert(target)
            {
                queue.push(target);
            }
        }
    }
    reached
}

/// The name an importer other than the root goes by: its `package.json`'s,
/// else a link package's at its path. A member some project also links under
/// an alias has a link package of each name, so a link alone cannot tell.
fn importer_name<'a>(
    graph: &'a LockfileGraph,
    member_manifests: &'a BTreeMap<&str, aube_manifest::PackageJson>,
    importer_path: &str,
) -> Option<&'a str> {
    member_manifests
        .get(importer_path)
        .and_then(|manifest| manifest.name.as_deref())
        .or_else(|| {
            workspace_package_for_importer(graph, importer_path).map(|pkg| pkg.name.as_str())
        })
}

fn workspace_package_for_importer<'a>(
    graph: &'a LockfileGraph,
    importer_path: &str,
) -> Option<&'a LockedPackage> {
    graph.packages.values().find(|pkg| {
        matches!(
            &pkg.local_source,
            Some(LocalSource::Link(path)) if path == Path::new(importer_path)
        )
    })
}

/// `npm ci` installs nothing under a `file:` directory linked from inside
/// another linked directory, so npm places what such a directory installs in
/// the outermost importer holding it, `host`, where Node still finds it, as
/// long as nothing else resolves differently: the host, the directories inside
/// it and the packages under them may each resolve a moved name only as
/// before or to the version they depend on. Moves each of `importer`'s
/// top-level packages, with its subtree, into the host on those terms, until
/// none moves, since a package can follow only once what it resolves from
/// has. What cannot move stays in the importer's `node_modules`, as with npm.
///
/// `links` holds every link record, by path, as `link:<resolved>`: a link
/// takes its path as a package does, and an importer's link dependency must
/// resolve to the same record afterwards.
fn hoist_into_host(
    placed: &mut BTreeMap<String, String>,
    links: &BTreeMap<String, String>,
    graph: &LockfileGraph,
    canonical: &BTreeMap<String, &LockedPackage>,
    importer: &str,
    host: &str,
    mut tops: BTreeSet<String>,
) {
    let scope = format!("{host}/");
    // What each importer and package in the host resolves each of its
    // dependencies to, beside the version it depends on. A link dependency
    // wants no version, so it may only resolve as before.
    let resolutions = |placed: &BTreeMap<String, String>| {
        let importers = graph
            .importers
            .iter()
            .filter(|(path, _)| *path == host || path.starts_with(&scope))
            .flat_map(|(path, deps)| {
                deps.iter().map(move |dep| {
                    let wanted = if is_npm_link(graph, dep) {
                        String::new()
                    } else {
                        super::canonical_key_from_dep_path(&dep.dep_path)
                    };
                    (path.clone(), dep.name.clone(), wanted)
                })
            });
        let packages = placed
            .range(scope.clone()..)
            .take_while(|(path, _)| path.starts_with(&scope))
            .filter_map(|(path, key)| Some((path, *canonical.get(key)?)))
            .flat_map(|(path, pkg)| {
                pkg.dependencies.iter().map(move |(name, value)| {
                    let wanted = super::child_canonical_key(name, value);
                    (path.clone(), name.clone(), wanted)
                })
            })
            .filter(|(_, _, wanted)| canonical.contains_key(wanted));
        importers
            .chain(packages)
            .map(|(consumer, name, wanted)| {
                let resolved = super::layout::resolve_nested_by(&consumer, &name, |path| {
                    placed.contains_key(path) || links.contains_key(path)
                })
                .and_then(|path| placed.get(&path).or_else(|| links.get(&path)).cloned());
                ((consumer, name), (resolved, wanted))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let mut moved = true;
    while moved {
        moved = false;
        for top in tops.clone() {
            let from = format!("{importer}/node_modules/{top}");
            let to = format!("{host}/node_modules/{top}");
            let held = placed.get(&to).or_else(|| links.get(&to)).cloned();
            let Some(key) = placed.get(&from).cloned() else {
                tops.remove(&top);
                continue;
            };
            if held.as_ref().is_some_and(|held| *held != key) {
                continue;
            }
            let before = resolutions(placed);
            let subtree: Vec<(String, String)> = placed
                .range(from.clone()..)
                .take_while(|(path, _)| path.starts_with(&from))
                .filter(|(path, _)| {
                    path[from.len()..].is_empty() || path[from.len()..].starts_with('/')
                })
                .map(|(path, key)| (path.clone(), key.clone()))
                .collect();
            for (path, _) in &subtree {
                placed.remove(path);
            }
            // A host already holding the same version serves the importer
            // as it is, so the importer's copy only goes.
            let relocated: Vec<String> = if held.is_none() {
                subtree
                    .iter()
                    .map(|(path, key)| {
                        let path = format!("{to}{}", &path[from.len()..]);
                        placed.insert(path.clone(), key.clone());
                        path
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let intact =
                resolutions(placed)
                    .into_iter()
                    .all(|((consumer, name), (resolved, wanted))| {
                        let consumer = match consumer.strip_prefix(&to) {
                            Some(rest)
                                if held.is_none() && (rest.is_empty() || rest.starts_with('/')) =>
                            {
                                format!("{from}{rest}")
                            }
                            _ => consumer.clone(),
                        };
                        resolved.as_ref() == Some(&wanted)
                            || before
                                .get(&(consumer, name))
                                .is_some_and(|(was, _)| *was == resolved)
                    });
            if intact {
                tops.remove(&top);
                moved = true;
            } else {
                for path in relocated {
                    placed.remove(&path);
                }
                placed.extend(subtree);
            }
        }
    }
}

/// The `file:` directories in `file_links` in the order npm reaches them:
/// through the links to them, a level at a time from the root and the members
/// it links, in npm's path collation within a level, and any it cannot reach
/// last.
fn file_link_discovery_order<'g>(
    graph: &'g LockfileGraph,
    file_links: &BTreeSet<&'g str>,
) -> Vec<&'g str> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut order = Vec::new();
    let mut level: BTreeSet<&str> = BTreeSet::from(["."]);
    while !level.is_empty() {
        let mut next = BTreeSet::new();
        let mut ordered: Vec<&str> = level.into_iter().collect();
        ordered.sort_by(|a, b| aube_util::pkg::locale_compare(a, b));
        for importer in ordered {
            if !seen.insert(importer) {
                continue;
            }
            if file_links.contains(importer) {
                order.push(importer);
            }
            // The root links every member, so they are a level below it.
            if importer == "." {
                next.extend(
                    graph
                        .importers
                        .keys()
                        .map(String::as_str)
                        .filter(|path| *path != "." && !file_links.contains(path)),
                );
            }
            next.extend(
                graph
                    .importers
                    .get(importer)
                    .into_iter()
                    .flatten()
                    .filter_map(|dep| graph.link_importer(dep))
                    .filter(|target| file_links.contains(target) && !seen.contains(target)),
            );
        }
        level = next;
    }
    order.extend(file_links.iter().filter(|path| !seen.contains(*path)));
    order
}

fn non_link_roots(graph: &LockfileGraph, roots: &[DirectDep]) -> Vec<DirectDep> {
    roots
        .iter()
        .filter(|dep| !is_npm_link(graph, dep))
        .cloned()
        .collect()
}

/// Whether npm writes `dep` as a link: a local directory, linked or copied.
/// Both are emitted out of band, as npm's `link: true` pair, so neither
/// belongs in the hoisted `name@version` tree.
fn is_npm_link(graph: &LockfileGraph, dep: &DirectDep) -> bool {
    graph.packages.get(&dep.dep_path).is_some_and(|pkg| {
        matches!(
            pkg.local_source,
            Some(LocalSource::Link(_) | LocalSource::Directory(_))
        )
    })
}

/// Where npm links each edge to the importer `target`, whose link records
/// resolve to `resolved`: at the root under the name the edge gives it, unless
/// something else holds that name there, when npm nests the link in the
/// dependent's own `node_modules`, as [`emit_file_dep_links`] does for a
/// directory that is no importer. The root's own links hold the root.
fn importer_link_paths(
    graph: &LockfileGraph,
    target: &str,
    resolved: &str,
    placed: &BTreeMap<String, String>,
    member_links: &BTreeMap<&str, &str>,
    packages: &BTreeMap<String, WriteNpmPackage>,
) -> BTreeSet<String> {
    graph
        .importers
        .iter()
        .flat_map(|(dependent, deps)| deps.iter().map(move |dep| (dependent, dep)))
        .filter(|(_, dep)| graph.link_importer(dep) == Some(target))
        .map(|(dependent, dep)| {
            let root_key = format!("node_modules/{}", dep.name);
            let taken = dependent != "."
                && (placed.contains_key(&root_key)
                    || member_links
                        .get(dep.name.as_str())
                        .is_some_and(|member| *member != target)
                    || packages
                        .get(&root_key)
                        .is_some_and(|entry| entry.resolved.as_deref() != Some(resolved)));
            if taken {
                format!("{dependent}/node_modules/{}", dep.name)
            } else {
                root_key
            }
        })
        .collect()
}

/// npm emits each `file:` local directory dependency as a pair
/// of `packages` entries:
///
/// ```json
/// "local-pkg":              { "name": "local-utils", "version": "1.0.0" },
/// "node_modules/local-utils": { "resolved": "local-pkg", "link": true }
/// ```
///
/// The first is keyed by the dep's on-disk path (npm strips the `file:`
/// prefix and a leading `./`, but keeps `../` parent climbs), carries
/// only `name`/`version`, and is what `npm ci` validates the root
/// `dependencies` entry against. The second is the `node_modules/<name>`
/// symlink record pointing back at that path.
///
/// `LocalSource::Link` gets the SAME pair, with one exception. npm has no
/// separate encoding for `link:` — a `file:` directory dependency is
/// already written as a link record — so the two only differ inside aube,
/// where `Link` skips the virtual store. The exception is a workspace
/// MEMBER, which is also a `Link` but whose pair the importer/workspace
/// pass below owns. A member is exactly a link whose TARGET is an
/// importer, so ask `graph.importers` directly.
///
/// That guard is belt-and-braces, not load-bearing, and the comment says
/// so rather than implying a correctness dependency that does not exist:
/// this function runs BEFORE the workspace pass, which rewrites the same
/// two keys and wins on ordering alone — deleting the guard leaves the
/// whole crate's tests green (measured). It is here to state which pass
/// owns a member instead of resting that on pass order.
///
/// Not `workspace_package_for_importer`: that asks "is there a package
/// linking AT this path", which a plain `link:` dep answers about
/// ITSELF — it is the package linking at its own target — so using it
/// here silently skips every dep this function exists to emit.
///
/// This function used to take `Directory`/`Tarball` only, on the stated
/// grounds that "the importer/workspace machinery already emits their
/// pair" for every `Link`. That is true of a workspace member and false
/// of a `link:` to a plain directory, which has no importer entry at all
/// — so nothing emitted it, `non_link_roots` also kept it out of the
/// hoist tree, and it vanished from the lockfile. nub's own freshness
/// check then read the importer as having zero direct deps and failed
/// every later `--frozen-lockfile` with `manifest adds <name>@link:…`.
fn emit_file_dep_links<'a>(
    graph: &'a LockfileGraph,
    links: &'a LinkEntries,
    roots: &[DirectDep],
    importer_path: &str,
    root_claimed: &BTreeSet<String>,
    packages: &mut BTreeMap<String, WriteNpmPackage<'a>>,
) {
    for dep in roots {
        let Some(pkg) = graph.packages.get(&dep.dep_path) else {
            continue;
        };
        let resolved = match &pkg.local_source {
            Some(local @ (LocalSource::Directory(_) | LocalSource::Link(_))) => {
                npm_file_dep_path(&local.path_posix())
            }
            _ => continue,
        };
        if graph.link_importer(dep).is_some() {
            continue;
        }
        let manifest = links.manifests.get(&resolved);
        let mut entry = links.entry(&resolved, &pkg.name, Some(&pkg.version), manifest);
        if let Some(manifest) = manifest {
            entry.dependencies = npm_dependencies(manifest);
            entry.dev_dependencies = borrow_map(&manifest.dev_dependencies);
            entry.optional_dependencies = borrow_map(&manifest.optional_dependencies);
        }
        packages.insert(resolved.clone(), entry);

        // npm hoists the first target to the root and NESTS a conflicting
        // one under the importer that wants it, which is the only way the
        // format can express two members depending on the same NAME at
        // different paths. Measured, npm 11.19.0, members `a`→`vendor/one` and
        // `b`→`vendor/two`:
        //
        //     "node_modules/shared":            { resolved: "vendor/one" }
        //     "packages/b/node_modules/shared": { resolved: "vendor/two" }
        //
        // Keying every link at the root unconditionally made the last
        // writer win, so `a` silently resolved to `b`'s package — no error,
        // a wrong module. Take the root slot only if it is free or already
        // points at this exact target; otherwise nest.
        //
        // `packages` alone cannot answer that, because it is still being
        // built: the hoist tree and the workspace pass both serialize AFTER
        // this one and can claim the same root alias. A root registry dep
        // aliased `shared` plus a member's `shared = file:…` hit exactly
        // that — the link went to root while the slot looked free, the
        // later hoist pass overwrote it, and the member's link vanished
        // from the lockfile entirely rather than merely moving. Hence
        // `root_claimed`, read off the hoist tree's own top level plus the
        // member roster before either pass runs. Measured, npm 11.19.0:
        //
        //     "node_modules/shared":                 <the registry package>
        //     "packages/app/node_modules/shared":    { resolved: "vendor/local" }
        let is_root_importer = importer_path == "." || importer_path.is_empty();
        let root_key = format!("node_modules/{}", dep.name);
        let taken_by_other = match packages.get(&root_key) {
            Some(existing) => existing.resolved.as_deref() != Some(resolved.as_str()),
            None => !is_root_importer && root_claimed.contains(dep.name.as_str()),
        };
        let key = if taken_by_other && !is_root_importer {
            format!("{importer_path}/node_modules/{}", dep.name)
        } else {
            root_key
        };
        packages.insert(
            key,
            WriteNpmPackage {
                resolved: Some(resolved),
                link: true,
                ..Default::default()
            },
        );
    }
}

/// Render the lockfile path key for a local dep's package entry the way
/// npm does: drop a leading `./` (npm normalizes `file:./local-pkg` to
/// `local-pkg`) but preserve `../` climbs verbatim (`file:../sib` →
/// `../sib`).
///
/// The path arrives PROJECT-ROOT-relative whichever importer declared
/// it — `aube_resolver::local_source::rebase_local` rewrites every
/// variant that way precisely so downstream code can resolve it with one
/// `project_root.join(rel)` — and npm's keys are project-root-relative
/// too, so the two frames already agree and nothing needs re-anchoring.
///
/// This used to take an `importer_path` and prepend it, on the stated
/// belief that "for a non-root importer the stored path is
/// importer-relative". That belief contradicted `rebase_local`, and the
/// result was a doubled prefix: a member `packages/app` declaring
/// `file:../../vendor/local-pkg` was keyed `packages/app/vendor/local-pkg`,
/// a path matching nothing on disk, where npm writes `vendor/local-pkg`
/// (measured, npm 11.19.0). Root importers were unaffected, which is why it
/// went unnoticed.
fn npm_file_dep_path(path_posix: &str) -> String {
    path_posix
        .strip_prefix("./")
        .unwrap_or(path_posix)
        .to_string()
}

type DepSections<'a> = (
    BTreeMap<&'a str, &'a str>,
    BTreeMap<&'a str, &'a str>,
    BTreeMap<&'a str, &'a str>,
);

fn dep_sections_from_direct_deps(deps: &[DirectDep]) -> DepSections<'_> {
    let mut dependencies = BTreeMap::new();
    let mut dev_dependencies = BTreeMap::new();
    let mut optional_dependencies = BTreeMap::new();

    for dep in deps {
        let rendered = dep.specifier.as_deref().unwrap_or_else(|| {
            super::dep_value_as_version(&dep.name, super::dep_path_tail(&dep.name, &dep.dep_path))
        });
        match dep.dep_type {
            DepType::Production => {
                dependencies.insert(dep.name.as_str(), rendered);
            }
            DepType::Dev => {
                dev_dependencies.insert(dep.name.as_str(), rendered);
            }
            DepType::Optional => {
                optional_dependencies.insert(dep.name.as_str(), rendered);
            }
        }
    }

    (dependencies, dev_dependencies, optional_dependencies)
}
/// Compute the set of canonical keys (`name@version`) reachable from
/// the root importer's direct deps of a given type. Traversal follows
/// `LockedPackage.dependencies`, dropping peer suffixes so the visited
/// keys match the canonical map built at the top of [`write`].
/// BFS over the locked graph refusing to cross edges of the
/// `excluded` types (empty = plain reachability). npm's `dev` /
/// `optional` flags mean "every install path crosses a dev /
/// optional edge", so a package earns a flag iff it drops out of
/// the set when those edges are off-limits (and `devOptional` iff it
/// drops out only when both are). Root edges carry their importer dep
/// type; below the root the only typed edges are
/// `optionalDependencies` (a dependency's `devDependencies` are
/// never installed), so the `Dev` exclusion filters seeds only,
/// while the `Optional` exclusion also filters child edges. A peer edge
/// — a child the package declares only as a peer, recorded by placement
/// or merged by the peer pass — is crossed unless `cross_peer_edges` is
/// off, which is how npm's `peer` flag is derived.
fn reachable_without(
    canonical: &BTreeMap<String, &LockedPackage>,
    roots: &[DirectDep],
    excluded: &[DepType],
    cross_peer_edges: bool,
) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for dep in roots {
        if excluded.contains(&dep.dep_type) {
            continue;
        }
        let key = super::canonical_key_from_dep_path(&dep.dep_path);
        if canonical.contains_key(&key) && out.insert(key.clone()) {
            queue.push_back(key);
        }
    }
    while let Some(key) = queue.pop_front() {
        let Some(pkg) = canonical.get(&key).copied() else {
            continue;
        };
        for (child_name, child_value) in &pkg.dependencies {
            if excluded.contains(&DepType::Optional)
                && pkg.optional_dependencies.contains_key(child_name)
            {
                continue;
            }
            // Its tarball ships this one ([`LockedPackage::bundled_packages`]).
            if pkg.bundled_dependencies.contains(child_name) {
                continue;
            }
            if !cross_peer_edges
                && pkg.peer_dependencies.contains_key(child_name)
                && !pkg.declared_dependencies.contains_key(child_name)
            {
                continue;
            }
            let child_key = super::child_canonical_key(child_name, child_value);
            if canonical.contains_key(&child_key) && out.insert(child_key.clone()) {
                queue.push_back(child_key);
            }
        }
    }
    out
}
/// `bin` entries as npm writes them (`npm-normalize-package-bin`): each name
/// is the last segment of its path, and each target a path from the package
/// root with `.`, `..` and empty segments resolved. An entry where either
/// comes out empty is dropped.
pub(super) fn npm_bin<'s>(
    entries: impl IntoIterator<Item = (&'s str, &'s str)>,
) -> BTreeMap<Cow<'s, str>, Cow<'s, str>> {
    entries
        .into_iter()
        .filter_map(|(name, target)| {
            let name = name
                .split(['/', '\\', ':'])
                .rfind(|segment| !segment.is_empty())?;
            let name = path_from_root(name)?;
            Some((name, path_from_root(target)?))
        })
        .collect()
}

/// `path.join('/', path).slice(1)` over a path with either separator.
fn path_from_root(path: &str) -> Option<Cow<'_, str>> {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    if segments.is_empty() {
        return None;
    }
    let mut joined = segments.join("/");
    if path.ends_with(['/', '\\']) {
        joined.push('/');
    }
    Some(if joined == path {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(joined)
    })
}

/// `manifest`'s `dependencies` as npm reads them, without a name its
/// `optionalDependencies` also declares.
fn npm_dependencies(manifest: &aube_manifest::PackageJson) -> BTreeMap<&str, &str> {
    manifest
        .dependencies
        .iter()
        .filter(|(name, _)| !manifest.optional_dependencies.contains_key(*name))
        .map(|(name, spec)| (name.as_str(), spec.as_str()))
        .collect()
}

fn borrow_map(m: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// npm's preferred keys lead at every depth: npm 11.20.0 writes a root
    /// depending on `ms` and `version` as `"version", "ms"`.
    #[test]
    fn a_preferred_key_leads_a_dependency_map() {
        let deps = BTreeMap::from([("ms", "2.1.3"), ("version", "0.1.2")]);
        assert_eq!(
            serde_json::to_string(&NpmOrder(&deps)).unwrap(),
            r#"{"version":"0.1.2","ms":"2.1.3"}"#
        );
    }
}
