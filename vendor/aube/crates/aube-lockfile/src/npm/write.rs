use crate::{DepType, DirectDep, Error, LocalSource, LockedPackage, LockfileGraph};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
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
    /// npm `extraneous: true`: nothing reaches the package, which a tree
    /// built from nothing keeps, and which then carries no other flag.
    extraneous: bool,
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
            extraneous,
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
            ("extraneous", *extraneous),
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
    bundle_dependencies: Vec<&'a str>,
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
            bundle_dependencies: pkg
                .bundled_dependencies
                .iter()
                .map(String::as_str)
                .collect(),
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
            // `true` is every production dependency, as npm normalizes it.
            bundle_dependencies: manifest
                .bundled_dependencies
                .as_ref()
                .map(|bundled| bundled.names(&manifest.dependencies))
                .unwrap_or_default(),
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
            bundle_dependencies,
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
            bundle_dependencies,
            ..Default::default()
        }
    }
}

/// What npm copies into the entry of a package it reads from a directory
/// (the root, a workspace member, a `file:` directory) from that
/// `package.json`, all three alike ([`PkgMeta::manifest`]); each caller
/// fills the dependency sections from the graph.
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
    let text = render(path, graph, manifest)?;
    crate::atomic_write_lockfile(path, text.as_bytes(), crate::LockfileKind::Npm)
}

/// The text [`write`] puts in the file.
pub(crate) fn render(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Result<String, Error> {
    let canonical = canonical_packages(graph);
    super::check_edges(path, graph, &canonical)?;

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
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let member_manifests = member_manifests(project_dir, graph);
    let file_links = file_links(graph, manifest);
    let links = LinkEntries::new(graph, path, project_dir);
    // npm takes a `file:` range from the package that lists it, so a folder goes by the
    // version in its manifest, which is what npm checks a link against.
    let folder_version = |key: &str| {
        let dir = links.dirs.get(key)?;
        let own = links.manifests.get(dir);
        let manifest = own.or_else(|| member_manifests.get(dir.as_str()));
        let version = manifest.and_then(|manifest| manifest.version.clone());
        Some(version.unwrap_or_else(|| "*".to_string()))
    };
    let exact_ranges: BTreeMap<String, String> = canonical
        .iter()
        .map(|(key, pkg)| {
            let range = folder_version(key).unwrap_or_else(|| pkg.exact_range());
            (key.clone(), range)
        })
        .collect();

    let synthesized_peer = |importer_path: &str, dep: &DirectDep| {
        synthesized_peer(graph, manifest, &member_manifests, importer_path, dep)
    };

    let Tree {
        placed,
        link_slots,
        flags: tree_flags,
        in_bundle,
        repairs_alone,
    } = place_tree(
        path,
        graph,
        manifest,
        &canonical,
        &links.dirs,
        &member_manifests,
        &file_links,
    );
    let flags_at = |loc: &str| tree_flags.get(loc).copied();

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

    // npm records a link as a pair, the link and an entry under the path of the
    // directory it points at:
    //
    //     "local-pkg":                { "name": "local-utils", "version": "1.0.0" },
    //     "node_modules/local-utils": { "resolved": "local-pkg", "link": true }
    //
    // `link:` and `file:` directories get the same pair, npm having no separate
    // encoding for `link:`. An importer's entry (a member's, or a `file:`
    // directory's inside the project) is written with the importers below.
    let linked: BTreeSet<&str> = link_slots.values().map(String::as_str).collect();
    for (key, dir) in &links.dirs {
        if linked.contains(dir.as_str())
            && !dir.is_empty()
            && !graph.importers.contains_key(dir)
            && !packages.contains_key(dir)
        {
            let entry = links.folder(dir, canonical[key], flags_at(dir));
            packages.insert(dir.clone(), entry);
        }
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
        // Its own file says what the project is. The link in the graph stands in for one
        // that can't be read: bun.lock has a path for a version there, and no peers.
        let own = disk_manifest.filter(|own| own.name.is_some() || own.version.is_some());
        let member_version = match own {
            Some(own) => own.version.as_deref(),
            None => linked.and_then(|link| link.recorded_version()),
        };
        let peer_dependencies = match (own, linked) {
            (Some(own), _) => borrow_map(&own.peer_dependencies),
            (None, Some(link)) => borrow_map(&link.peer_dependencies),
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
                ..links.entry(
                    importer_path,
                    member_name,
                    member_version,
                    disk_manifest,
                    flags_at(importer_path),
                )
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
        // both sections keeps both.
        let mut optional_deps: BTreeMap<&str, &str> = pkg
            .optional_dependencies
            .iter()
            .filter_map(|(name, value)| listed_range(pkg, &canonical, &exact_ranges, name, value))
            .collect();
        let mut deps: BTreeMap<&str, &str> = pkg
            .dependencies
            .iter()
            .filter(|(name, _)| !pkg.optional_dependencies.contains_key(*name))
            .filter_map(|(name, value)| listed_range(pkg, &canonical, &exact_ranges, name, value))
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

        // npm's flags for this copy, from the edges that reach it in the
        // tree (`calc-dep-flags.js`). An optional dep of a dev dep takes
        // both `dev` and `optional`, and npm ci relies on `optional` to skip
        // a platform-mismatched package: `devOptional` there fails with
        // EBADPLATFORM. `devOptional` is only for a copy one path needs as
        // dev and another as optional, which neither omit may drop. A copy
        // no edge reaches is `extraneous` alone.
        let flags = flags_at(install_path);
        let reached = flags.is_some();
        let super::place::Flags {
            dev,
            optional,
            dev_optional,
            peer,
            extraneous: _,
        } = flags.unwrap_or(super::place::Flags::NONE);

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
        let mut metadata = PkgMeta::registry(pkg);
        let alone = repairs_alone.get(install_path).into_iter().flatten();
        let alone = alone.filter_map(|peer| pkg.peer_dependencies.get_key_value(peer));
        metadata
            .peer_dependencies
            .extend(alone.map(|(peer, range)| (peer.as_str(), range.as_str())));

        packages.insert(
            install_path.clone(),
            WriteNpmPackage {
                name: alias_name,
                version: pkg.recorded_version(),
                resolved,
                integrity: pkg.integrity.as_deref(),
                dependencies: deps,
                optional_dependencies: optional_deps,
                extraneous: !reached,
                dev,
                optional,
                peer,
                dev_optional,
                has_shrinkwrap: pkg.has_shrinkwrap,
                in_bundle: in_bundle.contains(install_path),
                ..metadata.into()
            },
        );

        // The bundle sits below its bundler with its bundler's flags, and
        // `optional` too where only optional edges reach it: the bundler's
        // `optionalDependencies`, or optional ones inside the bundle.
        let optional_within = super::bundle::optional_within(pkg);
        let production = reached && !dev && !optional && !dev_optional;
        for (bundled, optional_within) in pkg.bundled().iter().zip(optional_within) {
            let optional = optional || reached && optional_within;
            let production = production && !optional_within;
            let mut entry = bundled.entry.clone();
            for (flag, set) in [
                ("extraneous", !reached),
                ("dev", dev),
                ("devOptional", reached && !production && !dev && !optional),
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

    // As npm formats it: indented as the project's `package.json` is, with its
    // line ending, whatever the lockfile it replaces had, and a last newline.
    let style = aube_util::package_json::read(project_dir.join("package.json"))
        .map(|manifest| aube_manifest::JsonStyle {
            trailing_newline: true,
            ..aube_manifest::detect_json_style(&manifest)
        })
        .unwrap_or_default();
    aube_manifest::serialize_json_with_style(&doc, &style)
        .map_err(|e| Error::parse(path, e.to_string()))
}

/// Whether `dep` is a required peer the importer at `importer_path` only
/// declares, which nothing else provides. The resolver seeds one as a
/// production direct dep under auto-install-peers, the shape the freshness
/// check compares the manifest against; npm flags its provider `peer: true`
/// all the same, since no dependency edge reaches it. Recognized by that
/// shape (a production direct dep whose specifier is the importer's declared
/// peer range and that no dependency section declares), since `DirectDep`
/// carries no provenance. The importer's own `package.json` says what it
/// declares; a link in the graph stands in for one that can't be read.
fn synthesized_peer(
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    member_manifests: &BTreeMap<&str, aube_manifest::PackageJson>,
    importer_path: &str,
    dep: &DirectDep,
) -> bool {
    if dep.dep_type != DepType::Production {
        return false;
    }
    let own = match importer_path {
        "." => Some(manifest),
        _ => member_manifests.get(importer_path),
    };
    let (peer_range, declared) = if let Some(own) = own {
        (
            own.peer_dependencies.get(&dep.name),
            own.dependencies.contains_key(&dep.name)
                || own.dev_dependencies.contains_key(&dep.name)
                || own.optional_dependencies.contains_key(&dep.name),
        )
    } else if let Some(pkg) = workspace_package_for_importer(graph, importer_path) {
        (
            pkg.peer_dependencies.get(&dep.name),
            pkg.declared_dependencies.contains_key(&dep.name)
                || pkg.optional_dependencies.contains_key(&dep.name),
        )
    } else {
        return false;
    };
    !declared && peer_range.is_some_and(|range| dep.specifier.as_deref() == Some(range))
}

/// Every install path `write` records for `graph` at `path`, but the
/// packages nothing reaches, which it flags `extraneous` and no install
/// creates: npm's tree, as a hoisted install lays it out. What a package's
/// tarball bundles is not here; the tarball brings it.
pub fn tree(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> BTreeMap<String, crate::NpmNode> {
    let canonical = canonical_packages(graph);
    let project_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let member_manifests = member_manifests(project_dir, graph);
    let file_links = file_links(graph, manifest);
    let Tree {
        placed,
        link_slots,
        flags,
        ..
    } = place_tree(
        path,
        graph,
        manifest,
        &canonical,
        &folder_dirs(graph, project_dir),
        &member_manifests,
        &file_links,
    );
    placed
        .into_iter()
        .filter(|(at, _)| flags.contains_key(at))
        .map(|(at, key)| (at, crate::NpmNode::Package(key)))
        .chain(
            link_slots
                .into_iter()
                .map(|(at, target)| (at, crate::NpmNode::Link(target))),
        )
        .collect()
}

/// The first of [`LockfileGraph::nested_peers`] that [`write`] puts elsewhere, for a `graph`
/// that was read from the npm lockfile at `path`. The others have no better place.
pub fn misplaced_peer<'g>(
    path: &Path,
    graph: &'g LockfileGraph,
    manifest: &aube_manifest::PackageJson,
) -> Option<&'g str> {
    if graph.nested_peers.is_empty() {
        return None;
    }
    let tree = tree(path, graph, manifest);
    let mut peers = graph.nested_peers.iter();
    peers
        .find(|peer| !tree.contains_key(*peer))
        .map(String::as_str)
}

/// Packages by what an edge to them names ([`super::canonical_child`]),
/// ignoring the peer-context suffix, so that lookups from parent deps resolve
/// to one canonical entry even if the graph has several contextualized
/// variants. A folder goes by its dep path alone, so that comparing two keys
/// tells whether they lead to the same one.
fn canonical_packages(graph: &LockfileGraph) -> BTreeMap<String, &LockedPackage> {
    let mut canonical: BTreeMap<String, &LockedPackage> = BTreeMap::new();
    let packages = graph.packages.values();
    for pkg in packages.filter(|pkg| !super::is_folder(&pkg.local_source)) {
        canonical.entry(pkg.source_key()).or_insert(pkg);
    }
    // Edges to these lead to their dep path. npm writes most as ordinary package
    // entries with a `resolved:` of their own, a `file:` tarball included, and a
    // folder as a link.
    for pkg in graph.packages.values() {
        if matches!(
            pkg.local_source,
            Some(
                LocalSource::Git(_)
                    | LocalSource::RemoteTarball(_)
                    | LocalSource::Tarball(_)
                    | LocalSource::Directory(_)
                    | LocalSource::Link(_)
            )
        ) {
            canonical
                .entry(super::canonical_key_from_dep_path(&pkg.dep_path))
                .or_insert(pkg);
        }
    }
    canonical
}

/// The directory each of the graph's links points at, by its package's
/// canonical key, as npm records it: an importer by its path, the root as
/// `""`, any other by its path from the project.
fn folder_dirs(graph: &LockfileGraph, project_dir: &Path) -> BTreeMap<String, String> {
    graph
        .packages
        .values()
        .filter(|pkg| super::is_folder(&pkg.local_source))
        .filter_map(|pkg| {
            let dir = match graph.linked_importer(pkg) {
                Some(importer) => importer.to_string(),
                None => npm_file_dep_path(pkg.local_source.as_ref()?.path()?, project_dir),
            };
            let dir = if dir == "." { String::new() } else { dir };
            Some((super::canonical_key_from_dep_path(&pkg.dep_path), dir))
        })
        .collect()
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

/// npm's tree for a graph: each package by install path, as its canonical
/// key, each link by install path, to its target, npm's flags and
/// `inBundle` by install path, and [`super::place::Placement::repairs_alone`].
struct Tree {
    placed: BTreeMap<String, String>,
    link_slots: BTreeMap<String, String>,
    flags: BTreeMap<String, super::place::Flags>,
    in_bundle: BTreeSet<String>,
    repairs_alone: BTreeMap<String, Vec<String>>,
}

/// Where npm puts what `graph` installs, and what it flags each copy.
/// `folders` is what [`folder_dirs`] gives.
fn place_tree(
    path: &Path,
    graph: &LockfileGraph,
    manifest: &aube_manifest::PackageJson,
    canonical: &BTreeMap<String, &LockedPackage>,
    folders: &BTreeMap<String, String>,
    member_manifests: &BTreeMap<&str, aube_manifest::PackageJson>,
    file_links: &BTreeSet<&str>,
) -> Tree {
    let roots = graph.importers.get(".").cloned().unwrap_or_default();
    // A rewrite starts from the tree the existing file records, as npm's
    // does; a write with no file places everything as npm builds a tree
    // from nothing.
    let seed = existing_tree(path, canonical);

    // Each member goes by its `name@version` as well: the resolver binds a
    // range dependency on it to the member, then unlinks members again after
    // peer contexts, which leaves the importer's row a bare `name@version`
    // with no package behind it.
    let mut link_dirs = folders.clone();
    for (path, member) in member_manifests {
        if let (Some(name), Some(version)) = (&member.name, &member.version)
            && !file_links.contains(*path)
        {
            let key = format!("{name}@{version}");
            if !canonical.contains_key(&key) {
                link_dirs.insert(key, path.to_string());
            }
        }
    }
    // So does the root where a range links it, unless a member has its name.
    let is_member = |name: &String| {
        let mut members = member_manifests.values();
        members.any(|member| member.name.as_ref() == Some(name))
    };
    if let Some(name) = manifest.name.as_ref().filter(|name| !is_member(name)) {
        let key = format!("{name}@{}", manifest.version.as_deref().unwrap_or("0.0.0"));
        if !canonical.contains_key(&key) {
            link_dirs.insert(key, String::new());
        }
    }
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
    let mut root_held: BTreeMap<String, String> = BTreeMap::new();
    let mut root_packages: BTreeSet<&str> = BTreeSet::new();
    for dep in &roots {
        let key = super::canonical_key_from_dep_path(&dep.dep_path);
        if let Some(dir) = link_dirs.get(&key) {
            root_held.insert(format!("node_modules/{}", dep.name), dir.clone());
        } else if canonical.contains_key(&key) {
            root_packages.insert(&dep.name);
        }
    }
    for (path, name) in &members {
        if !root_packages.contains(name) {
            root_held.insert(format!("node_modules/{name}"), path.to_string());
        }
    }
    // Each edge's type, for its flags: a required peer the importer only
    // declares is a peer edge.
    let kind = |importer: &str, dep: &DirectDep| super::place::Kind {
        dev: dep.dep_type == DepType::Dev,
        optional: dep.dep_type == DepType::Optional,
        peer: synthesized_peer(graph, manifest, member_manifests, importer, dep),
    };
    let place = |seed| {
        let held = root_held.clone();
        let mut placement =
            super::place::Placement::new(graph, canonical, seed, held, &link_dirs, kind);
        placement.run();
        placement
    };
    let seeded = !seed.is_empty();
    let mut placement = place(seed);
    // Where the file has the other packages can keep a peer from the one that needs it, though
    // there is a tree with room for all of them. npm leaves that alone for most packages
    // ([`Placement::lacking`]). But if a peer could only stay below its package, all of them
    // count, and room for more of them is enough.
    if seeded {
        let nested = placement.has_given_back_peers();
        let lacking = placement.lacking(nested);
        if lacking > 0 {
            let anew = place(super::place::Seed {
                is_rewrite: true,
                nested_peers: placement.had_nested_peers().clone(),
                ..Default::default()
            });
            let left = anew.lacking(nested);
            if left == 0 || nested && left < lacking {
                placement = anew;
            }
        }
    }
    // The root's workspace edges reach every member as production. A
    // rewrite drops what that leaves extraneous.
    let tops = members.iter().map(|(path, _)| *path);
    let flags = placement.flags(tops.clone());
    let repairs_alone = placement.repairs_alone(tops);
    let in_bundle = placement.in_bundle(|dir| {
        let manifest = if dir.is_empty() {
            Some(manifest)
        } else {
            member_manifests.get(dir)
        };
        manifest
            .and_then(|m| {
                let bundled = m.bundled_dependencies.as_ref()?;
                Some(
                    bundled
                        .names(&m.dependencies)
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                )
            })
            .unwrap_or_default()
    });
    let (placed, link_slots) = placement.into_parts();
    Tree {
        placed,
        link_slots,
        flags,
        in_bundle,
        repairs_alone,
    }
}

/// The tree the existing file at `path` records, of what the graph still
/// holds: its packages by install path, as canonical keys, its links, and
/// where it has a package the graph no longer holds. A copy a package's
/// tarball ships is the writer's to put back from the bundler, so it is left
/// out, as is one older npm lists for a linked directory outside the project.
fn existing_tree(path: &Path, canonical: &BTreeMap<String, &LockedPackage>) -> super::place::Seed {
    let mut seed = super::place::Seed::default();
    let Ok(content) = crate::read_lockfile(path) else {
        return seed;
    };
    let Ok(mut raw) = crate::parse_json::<RawNpmLockfile>(path, &content) else {
        return seed;
    };
    super::read::normalize_install_path_prefixes(&mut raw);
    seed.is_rewrite = raw.lockfile_version.is_some();
    let in_bundle = |at: &str| raw.packages.get(at).is_some_and(|entry| entry.in_bundle);
    let installed = |at: &str| {
        super::read::inside_project(at)
            && (at.starts_with("node_modules/") || at.contains("/node_modules/"))
    };
    for (install_path, entry) in &raw.packages {
        if !installed(install_path) {
            continue;
        }
        if entry.link {
            if let Some(target) = entry.resolved.as_deref() {
                let links = if installed(target) {
                    &mut seed.pointers
                } else {
                    &mut seed.links
                };
                links.insert(install_path.clone(), target.to_string());
            }
            continue;
        }
        if entry.in_bundle && super::bundle::shipping_bundler(install_path, in_bundle).is_some() {
            continue;
        }
        let Some(name) = super::layout::package_name_from_install_path(install_path) else {
            continue;
        };
        let Some(version) = entry.version.as_deref() else {
            continue;
        };
        let key = format!("{name}@{version}");
        if canonical.contains_key(&key) {
            seed.placed.insert(install_path.clone(), key);
        } else {
            seed.dropped.insert(install_path.clone());
        }
    }
    let placed = &seed.placed;
    seed.pointers.retain(|_, copy| placed.contains_key(copy));
    seed
}

/// The entry npm writes under a linked directory's path. It carries the
/// directory's own `name` only where that differs from the directory's
/// basename, and npm's `dev` / `optional` / `devOptional` flags, which follow
/// the edges that reach the directory in the tree: an importer's
/// devDependencies reach it as dev, at any depth, since npm installs a
/// linked directory's dev dependencies too.
struct LinkEntries {
    /// Each linked directory, as [`folder_dirs`] gives them.
    dirs: BTreeMap<String, String>,
    /// Linked directories that are no importer, which still get their
    /// manifest's sections on their entry, as npm records them.
    manifests: BTreeMap<String, aube_manifest::PackageJson>,
    /// The names each directory is linked under.
    aliases: BTreeMap<String, BTreeSet<String>>,
    /// Whether a lockfile is being written from nothing.
    fresh: bool,
}

impl LinkEntries {
    fn new(graph: &LockfileGraph, lockfile: &Path, project_dir: &Path) -> Self {
        let dirs = folder_dirs(graph, project_dir);
        let manifests = dirs
            .values()
            .filter(|dir| !dir.is_empty() && !graph.importers.contains_key(*dir))
            .filter_map(|dir| {
                let manifest = aube_manifest::PackageJson::from_path(
                    &project_dir.join(dir).join("package.json"),
                )
                .ok()?;
                Some((dir.clone(), manifest))
            })
            .collect();
        let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for dep in graph.importers.values().flatten() {
            let key = super::canonical_key_from_dep_path(&dep.dep_path);
            if let Some(dir) = dirs.get(&key) {
                let names = aliases.entry(dir.clone()).or_default();
                names.insert(dep.name.clone());
            }
        }
        Self {
            dirs,
            manifests,
            aliases,
            fresh: !lockfile.exists(),
        }
    }

    /// The entry of a folder that is no importer, with its manifest's sections.
    fn folder<'a>(
        &'a self,
        dir: &str,
        pkg: &'a LockedPackage,
        flags: Option<super::place::Flags>,
    ) -> WriteNpmPackage<'a> {
        let manifest = self.manifests.get(dir);
        let version = match manifest {
            Some(manifest) => manifest.version.as_deref(),
            None => pkg.recorded_version(),
        };
        let mut entry = self.entry(dir, &pkg.name, version, manifest, flags);
        if let Some(manifest) = manifest {
            (
                entry.dependencies,
                entry.dev_dependencies,
                entry.optional_dependencies,
            ) = declared_sections(manifest);
        }
        entry
    }

    fn entry<'a>(
        &'a self,
        path: &str,
        name: &'a str,
        version: Option<&'a str>,
        manifest: Option<&'a aube_manifest::PackageJson>,
        flags: Option<super::place::Flags>,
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
        let flags = flags.unwrap_or(super::place::Flags::NONE);
        WriteNpmPackage {
            name: renamed.then_some(name),
            version,
            dev: flags.dev,
            optional: flags.optional,
            dev_optional: flags.dev_optional,
            ..manifest.map(manifest_metadata).unwrap_or_default()
        }
    }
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

/// Render the lockfile path key for a local dep's package entry the way
/// npm does: drop a leading `./` (npm normalizes `file:./local-pkg` to
/// `local-pkg`) but preserve `../` climbs verbatim (`file:../sib` →
/// `../sib`). An absolute path becomes one from the project, as npm records it.
///
/// The path arrives PROJECT-ROOT-relative whichever importer declared
/// it (`LocalSource::rebase`), and npm's keys are project-root-relative too,
/// so the two frames already agree and nothing needs re-anchoring.
///
/// This used to take an `importer_path` and prepend it, on the stated
/// belief that "for a non-root importer the stored path is
/// importer-relative". That belief was wrong, and the
/// result was a doubled prefix: a member `packages/app` declaring
/// `file:../../vendor/local-pkg` was keyed `packages/app/vendor/local-pkg`,
/// a path matching nothing on disk, where npm writes `vendor/local-pkg`
/// (measured, npm 11.19.0). Root importers were unaffected, which is why it
/// went unnoticed.
fn npm_file_dep_path(path: &Path, project_dir: &Path) -> String {
    let from_project = path
        .is_absolute()
        .then(|| pathdiff::diff_paths(path, project_dir));
    let path = from_project.flatten().unwrap_or_else(|| path.to_path_buf());
    let posix = path.to_string_lossy().replace('\\', "/");
    posix.strip_prefix("./").unwrap_or(&posix).to_string()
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

/// What `pkg`'s entry lists for one of its edges: the range its manifest declares,
/// which is what npm writes, or for a graph from a lockfile that keeps none
/// (pnpm's) the range that asks for the package it got. A range
/// [`LockfileGraph::pin_excluded_versions`] put in place of the declared one counts as
/// none. `None` for an edge with no entry to lead to, and for one that is only a peer.
fn listed_range<'a>(
    pkg: &'a LockedPackage,
    canonical: &BTreeMap<String, &LockedPackage>,
    exact_ranges: &'a BTreeMap<String, String>,
    name: &'a str,
    value: &str,
) -> Option<(&'a str, &'a str)> {
    let key = super::canonical_child(exact_ranges, name, value)?;
    let declared = pkg.declared_dependencies.get(name);
    let range = declared
        .filter(|range| **range != canonical[&key].exact_range())
        .unwrap_or(&exact_ranges[&key]);
    pkg.declares_dependency(name)
        .then_some((name, range.as_str()))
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
