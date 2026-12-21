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
            // As the manifest declares them, not as the resolver or a repair
            // left them (`debug@2.6.9` takes `supports-color` from the
            // compatibility database, as in pnpm's lockfile).
            peer_dependencies: pkg
                .manifest_peer_dependencies()
                .map(|(peer, range)| (peer.as_str(), range.as_str()))
                .collect(),
            peer_dependencies_meta: pkg
                .manifest_peer_dependencies_meta()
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
/// hoist + nest layout, so we rebuild it here. A rewrite keeps the root's
/// tree where the existing file has it; the `place` module places the rest,
/// and on a write with no file everything, as npm's Arborist builds a tree:
/// each package at the highest directory where it changes nothing that a
/// package or importer already resolves.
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
    let canonical = canonical_packages(graph);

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
    // (the `WriteNpmPackage` arena borrows them). An importer whose
    // manifest cannot be read has no entry.
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let member_manifests = member_manifests(project_dir, graph);
    let file_links = file_links(graph, manifest);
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

    let (placed, link_slots) = place_tree(path, graph, &canonical, &member_manifests, &file_links);

    // Build the JSON structure.
    let root_key = ""; // npm's root importer install path.

    let mut packages: BTreeMap<String, WriteNpmPackage> = BTreeMap::new();

    // Root importer entry — mirrors the manifest's dep fields, plus what npm
    // copies across from the project's own `package.json`.
    let (dependencies, dev_dependencies, optional_dependencies) = declared_sections(manifest);
    packages.insert(
        root_key.to_string(),
        WriteNpmPackage {
            name: manifest.name.as_deref(),
            version: manifest.version.as_deref(),
            dependencies,
            dev_dependencies,
            optional_dependencies,
            ..manifest_metadata(manifest)
        },
    );

    for deps in graph.importers.values() {
        emit_linked_dir_entries(graph, &links, deps, &mut packages);
    }
    for (slot, target) in &link_slots {
        packages.insert(
            slot.clone(),
            WriteNpmPackage {
                resolved: Some(target.clone()),
                link: true,
                ..Default::default()
            },
        );
    }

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

        // As its `package.json` declares them, like every directory entry;
        // from the graph only where that cannot be read.
        let (dependencies, dev_dependencies, optional_dependencies) = match disk_manifest {
            Some(manifest) => declared_sections(manifest),
            None => {
                let (mut dependencies, dev, optional) =
                    dep_sections_from_direct_deps(importer_roots);
                // The member's synthesized peer is listed under
                // `peerDependencies` only, as npm writes it.
                dependencies.retain(|name, _| {
                    !importer_roots
                        .iter()
                        .any(|dep| dep.name == *name && synthesized_peer(importer_path, dep))
                });
                (dependencies, dev, optional)
            }
        };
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
        // npm copies these sections from the manifest, so an edge outside
        // the declared ranges is not listed: a peer reached as a graph edge
        // goes under `peerDependencies` alone, and an edge only the resolver
        // has (`LockedPackage::manifest_links`) nowhere. A name declared in
        // both sections keeps both. Without declared ranges only peers are
        // told apart.
        let listed = |n: &str| -> bool {
            pkg.declared_dependencies.contains_key(n)
                || !(pkg.declared_dependencies_known || pkg.peer_dependencies.contains_key(n))
        };
        let mut optional_deps: BTreeMap<&str, &str> = pkg
            .optional_dependencies
            .iter()
            .filter(|(n, value)| {
                listed(n) && canonical.contains_key(&super::child_canonical_key(n, value))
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
                    && listed(n)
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
        // no edge reaches; npm lists it in the section that declares it.
        for name in &pkg.bundled_dependencies {
            if let Some(range) = pkg.declared_dependencies.get(name)
                && !optional_deps.contains_key(name.as_str())
            {
                let section = if pkg.declared_optional.contains(name) {
                    &mut optional_deps
                } else {
                    &mut deps
                };
                section.entry(name.as_str()).or_insert(range.as_str());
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
        // `optional` too where only optional edges reach it: the bundler's
        // `optionalDependencies`, or optional ones inside the bundle.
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
    crate::atomic_write_lockfile(path, body.as_bytes(), crate::LockfileKind::Npm)?;
    Ok(())
}

/// Where npm's tree puts each link of `graph`, by install path, to the
/// directory it points at: the link entries [`write`] records for it beside
/// `path`, which the hoisted linker places links by.
pub fn link_slots(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> BTreeMap<String, String> {
    let canonical = canonical_packages(graph);
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let member_manifests = member_manifests(project_dir, graph);
    let file_links = file_links(graph, manifest);
    place_tree(path, graph, &canonical, &member_manifests, &file_links).1
}

/// Packages by `name@version`, ignoring the peer-context suffix, so lookups
/// from parent deps resolve to one canonical entry even if the graph has
/// several contextualized variants.
fn canonical_packages(graph: &LockfileGraph) -> BTreeMap<String, &LockedPackage> {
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
    canonical
}

/// Each importer's `package.json` but the root's, read once up front so the
/// borrowed name/version/peer strings live as long as the entries that
/// borrow them. An importer whose manifest cannot be read has no entry.
fn member_manifests<'g>(
    project_dir: &Path,
    graph: &'g LockfileGraph,
) -> BTreeMap<&'g str, aube_manifest::PackageJson> {
    graph
        .importers
        .keys()
        .filter(|p| p.as_str() != ".")
        .filter_map(|p| {
            let m =
                aube_manifest::PackageJson::from_path(&project_dir.join(p).join("package.json"))
                    .ok()?;
            Some((p.as_str(), m))
        })
        .collect()
}

/// The importers `file:` dependencies link to, which npm writes as linked
/// directories rather than members. A member another one names by `file:`
/// stays a member.
fn file_links<'g>(
    graph: &'g LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> BTreeSet<&'g str> {
    let member_patterns = manifest
        .workspaces
        .as_ref()
        .map(|workspaces| workspaces.patterns().to_vec())
        .unwrap_or_default();
    graph
        .file_link_importers()
        .into_iter()
        .filter(|path| {
            member_patterns.is_empty()
                || !aube_workspace::matches_member_patterns(path, &member_patterns)
        })
        .collect()
}

/// Where npm puts what `graph` installs: each package by install path, as
/// its canonical key, and each link by install path, to its target.
fn place_tree<'g>(
    path: &Path,
    graph: &'g LockfileGraph,
    canonical: &'g BTreeMap<String, &'g LockedPackage>,
    member_manifests: &'g BTreeMap<&'g str, aube_manifest::PackageJson>,
    file_links: &BTreeSet<&str>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let roots = graph.importers.get(".").cloned().unwrap_or_default();
    // A rewrite keeps where the existing file put each package, through the
    // root's own tree, keyed by a sequence of "node_modules" path segments —
    // e.g. `["foo"]` for `node_modules/foo`, `["foo", "bar"]` for
    // `node_modules/foo/node_modules/bar`. Shared with bun (which renders the
    // same segment list as `foo/bar`). A write with no file to keep places
    // everything as npm builds a tree from nothing, root included.
    let preferred_roots = preferred_root_placements(path, canonical);
    let placed: BTreeMap<String, String> = if preferred_roots.is_empty() {
        BTreeMap::new()
    } else {
        let mut root_tree_roots = non_link_roots(graph, &roots);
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
                    .filter_map(|path| importer_name(graph, member_manifests, path)),
            )
            .filter(|name| !root_tree_roots.iter().any(|placed| placed.name == *name))
            .map(str::to_string)
            .collect();
        let mut root_names: BTreeSet<String> = root_tree_roots
            .iter()
            .map(|dep| dep.name.clone())
            .chain(root_links.iter().cloned())
            .collect();
        // A linked directory's dependency the existing file hoisted joins the
        // roots at that version, so the rewrite keeps npm's placement of it
        // and of its subtree. The preferred placements are otherwise gated on
        // reachability from the root's tree, which a directory's own
        // dependency never is.
        for (_, importer_roots) in graph.importers.iter().filter(|(p, _)| *p != ".") {
            for dep in non_link_roots(graph, importer_roots) {
                let key = super::canonical_key_from_dep_path(&dep.dep_path);
                if preferred_roots.get(&dep.name) == Some(&key)
                    && root_names.insert(dep.name.clone())
                {
                    root_tree_roots.push(dep);
                }
            }
        }
        super::build_hoist_tree_reserving(
            canonical,
            &root_tree_roots,
            Some(&preferred_roots),
            &root_links,
        )
        .into_iter()
        .map(|(segs, key)| (super::segments_to_install_path(&segs), key))
        .collect()
    };

    // The directory a link dependency points at, as npm records it: an
    // importer by its path, the root as `""`, any other directory by the
    // path its `file:` specifier names.
    let link_target = |dep: &DirectDep| -> Option<String> {
        let local = graph.packages.get(&dep.dep_path)?.local_source.as_ref()?;
        if !matches!(local, LocalSource::Link(_) | LocalSource::Directory(_)) {
            return None;
        }
        Some(match graph.link_importer(dep) {
            Some(".") => String::new(),
            Some(importer) => importer.to_string(),
            None => npm_file_dep_path(&local.path_posix()),
        })
    };
    let members: Vec<(&str, &str)> = graph
        .importers
        .keys()
        .filter(|path| path.as_str() != "." && !file_links.contains(path.as_str()))
        .filter_map(|path| {
            importer_name(graph, member_manifests, path).map(|name| (path.as_str(), name))
        })
        .collect();
    // The root's links, then each member's link at the root under its own
    // name, hold their slots before anything else is placed, but a package
    // the root itself depends on under a member's name keeps the slot.
    let mut root_held: BTreeMap<String, String> = roots
        .iter()
        .filter_map(|dep| Some((format!("node_modules/{}", dep.name), link_target(dep)?)))
        .collect();
    let root_package = |name: &str| {
        roots.iter().any(|dep| {
            dep.name == name
                && link_target(dep).is_none()
                && canonical.contains_key(&super::canonical_key_from_dep_path(&dep.dep_path))
        })
    };
    for (path, name) in &members {
        if !root_package(name) {
            root_held.insert(format!("node_modules/{name}"), path.to_string());
        }
    }
    let mut placement =
        super::place::Placement::new(graph, canonical, placed, root_held, link_target);
    placement.run();
    placement.into_parts()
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

/// npm records a link dependency to a directory that is no importer as a
/// pair, its entry under the directory's path plus a link record:
///
/// ```json
/// "local-pkg":              { "name": "local-utils", "version": "1.0.0" },
/// "node_modules/local-utils": { "resolved": "local-pkg", "link": true }
/// ```
///
/// This writes the entry, copied from the directory's `package.json`; the
/// link record is placed with the rest of the tree. `LocalSource::Link` and
/// `LocalSource::Directory` get the same pair, as npm has no separate encoding
/// for `link:`. A link to an importer (a member, or a `file:` directory inside
/// the project) is skipped here: its entry is the importer's own. Not
/// `workspace_package_for_importer`, which asks whether a package links AT a
/// path, and a plain `link:` dependency is the package linking at its own
/// target.
fn emit_linked_dir_entries<'a>(
    graph: &'a LockfileGraph,
    links: &'a LinkEntries,
    deps: &[DirectDep],
    packages: &mut BTreeMap<String, WriteNpmPackage<'a>>,
) {
    for dep in deps {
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
            (
                entry.dependencies,
                entry.dev_dependencies,
                entry.optional_dependencies,
            ) = declared_sections(manifest);
        }
        packages.insert(resolved, entry);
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
            if !pkg.manifest_links(child_name) {
                continue;
            }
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

/// The `dependencies`, `devDependencies` and `optionalDependencies` npm
/// records on a directory's entry (the root, a member, a `file:` directory):
/// its `package.json`'s as declared, a name in two sections in both, except
/// that `dependencies` keeps only what [`crate::npm_reads_dependency`] says
/// npm reads.
fn declared_sections(manifest: &aube_manifest::PackageJson) -> DepSections<'_> {
    let dependencies = manifest
        .dependencies
        .iter()
        .filter(|(name, _)| crate::npm_reads_dependency(manifest, name))
        .map(|(name, spec)| (name.as_str(), spec.as_str()))
        .collect();
    (
        dependencies,
        borrow_map(&manifest.dev_dependencies),
        borrow_map(&manifest.optional_dependencies),
    )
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
