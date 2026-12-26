pub mod bun;
mod declared;
pub mod dep_path_filename;
mod detect;
mod drift;
mod edit;
mod extensions;
pub mod graph_hash;
mod io;
mod kept_links;
pub mod merge;
pub mod npm;
mod override_blocks;
mod override_match;
pub mod patch_groups;
mod place;
pub mod pnpm;
mod project_links;
mod projects;
mod recorded_projects;
mod registries;
mod registry_archives;
mod source;
pub mod yarn;

pub use detect::{
    DeclarationSource, DeclaredPackageManager, ResolvedLockfileKind, declared_package_manager,
    declared_version_for, existing_lockfiles, family as lockfile_family,
    resolve_project_lockfile_kind,
};
pub use drift::{
    DriftStatus, effective_overrides, may_admit, overrides_with_catalogs, spell_out_overrides,
};
pub use edit::Changes;
pub use extensions::{AppliedExtension, npm_package_extensions_hash};
pub use io::{
    Error, LockfileKind, ParseOptions, RequiredElsewhere, as_locked, aube_lock_filename,
    build_canonical_map, detect_existing_lockfile_kind, lockfile_name, lockfile_to_read,
    parse_earlier_lockfile, parse_for_import, parse_json, parse_lockfile,
    parse_lockfile_for_projects, parse_lockfile_with_kind, parse_lockfile_with_kind_and_options,
    pnpm_lock_filename, read_lockfile, records_trusted_dependencies, rewrite_lockfile_as,
    sync_trusted_dependencies, write_lockfile, write_lockfile_as,
    write_lockfile_preserving_existing,
};
pub(crate) use io::{atomic_write_lockfile, current_git_branch};
pub use merge::{MergeReport, merge_branch_lockfiles, merge_conflicted_lockfile};
pub use override_blocks::{
    Projects, linked_directories, project_blocks, project_ident, without_peers,
};
pub use place::{kept_lockfile_dir, on_disk};
pub use project_links::{LinkChecks, ProjectChecks};
pub use projects::{ProjectFold, locked_key};
pub use recorded_projects::{EditedLockfile, project_label};
pub use registries::{AskedPackage, MergedRegistries, keys_go_by_address, registry_in_key};
pub use source::{
    GitSource, HostedGit, HostedGitHost, LocalSource, RemoteTarballSource, git_commits_match,
    git_remote_urls, git_source_identity, git_workspace_name, is_outside_npm_registry,
    names_absolute_path, names_git_subpath, parse_git_spec, parse_hosted_git,
    parse_hosted_git_tarball, registry_tarball_url_is_not_derivable, resolve_dep_edge,
    shared_local_dep_path, with_declared_subpath,
};

pub(crate) const EXTRA_PRESERVE_TARBALL_URL: &str = "__aube_preserve_tarball_url";

use aube_util::name_match::NamePatternSet;
use aube_util::named_registry::aliased_version;
use aube_util::overrides::{OverrideMap, Section};
use aube_util::pkg::PlainRanges;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// A package's `os`, `cpu` or `libc`: the string entries a platform check
/// reads, and the declared value npm's lockfile copies.
pub type PlatformList = aube_manifest::Platform;

/// What sits at one install path of npm's tree (`npm::tree`): a package, by
/// its canonical `name@version` key, or a link, by what it points at as
/// `package-lock.json` records it. That is a directory (`""` for the root)
/// or, for a link npm makes instead of nesting a package below a copy of
/// itself, the install path of that copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NpmNode {
    Package(String),
    Link(String),
}

/// A dependency that a `yarn.lock` has otherwise than the project's `resolutions` say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlockedResolution {
    /// The entry's key. There is none for a dependency that an entry was for, and is
    /// locked outside its range now that the entry is gone.
    pub entry: Option<String>,
    pub name: String,
    /// What to resolve the dependency from: the entry's value, or the declared range.
    pub range: String,
    /// The projects that have the dependency, by path.
    pub projects: BTreeSet<String>,
    /// The packages that have the dependency, by key.
    pub packages: BTreeSet<String>,
}

/// Represents a resolved dependency graph from any lockfile format.
#[derive(Debug, Clone, Default)]
pub struct LockfileGraph {
    /// Direct dependencies of the root project (and workspace packages).
    /// Key: importer path (e.g., "." for root), Value: list of (name, version) pairs.
    pub importers: BTreeMap<String, Vec<DirectDep>>,
    /// All resolved packages.
    pub packages: BTreeMap<String, LockedPackage>,
    /// The lockfile this was read from says in a key which named registry a package is
    /// from. See [`Self::names_registries`].
    pub registries_in_keys: bool,
    /// The workspace members that the npm lockfile this was read from has as
    /// registry packages. The graph links them.
    pub unlinked_members: BTreeSet<UnlinkedMember>,
    /// The required peers that the npm lockfile this was read from has in their package's
    /// own `node_modules`, by install path. npm finds no peer there, so `npm ci` refuses
    /// most such lockfiles. A write puts each one elsewhere if there is a place.
    pub nested_peers: BTreeSet<String>,
    /// Per-graph settings that round-trip through the lockfile header
    /// (pnpm v9's `settings:` block). Don't affect graph structure;
    /// stamped into the YAML when writing and read back when parsing,
    /// so subsequent installs see the same resolution-mode state.
    pub settings: LockfileSettings,
    /// Dependency overrides recorded in pnpm-lock.yaml's top-level
    /// `overrides:` block. Map of raw selector key → version specifier
    /// (or `npm:` alias). Keys are the user's verbatim selector
    /// strings — bare name, `foo>bar`, `foo@<2`, `**/foo`, or any
    /// combination. Round-tripped so subsequent installs can detect
    /// override drift on a string-compare of the key+value without
    /// re-running the resolver. The resolver parses these into
    /// `override_rule::OverrideRule`s at the start of each resolve
    /// pass.
    pub overrides: OverrideMap,
    /// pnpm's top-level `packageExtensionsChecksum:` — a `sha256-`
    /// prefixed `object-hash` of the effective `packageExtensions`
    /// config. Lets pnpm detect that the extensions changed (and the
    /// graph must be re-resolved) without re-reading every manifest.
    /// `None` when there are no package extensions (pnpm omits the
    /// field). Only the pnpm reader/writer touches this; other formats
    /// leave it `None`. Computed via
    /// [`pnpm::package_extensions_checksum`].
    pub package_extensions_checksum: Option<String>,
    /// pnpm's top-level `pnpmfileChecksum:` — a `sha256-` prefixed hash
    /// of the local pnpmfile contents (CRLF-normalized). Lets pnpm
    /// detect that a `.pnpmfile.cjs`/`.mjs` hook changed without
    /// re-running it. `None` when no local pnpmfile participates (pnpm
    /// omits the field). pnpm-only, like `package_extensions_checksum`.
    /// Computed via [`pnpm::pnpmfile_checksum`].
    pub pnpmfile_checksum: Option<String>,
    /// Names listed in the root manifest's `pnpm.ignoredOptionalDependencies`.
    /// The resolver drops entries in this set from every `optionalDependencies`
    /// map before enqueueing, matching pnpm's read-package hook. Round-tripped
    /// through pnpm-lock.yaml's top-level `ignoredOptionalDependencies:` list
    /// so drift detection can notice when the user edits the field.
    pub ignored_optional_dependencies: BTreeSet<String>,
    /// Per-package publish timestamps, keyed by canonical `name@version`
    /// (no peer suffix). Round-trips through pnpm-lock.yaml's top-level
    /// `time:` block so `--resolution-mode=time-based` can compute a
    /// `publishedBy` cutoff from packages already in the lockfile
    /// without re-fetching packuments.
    pub times: BTreeMap<String, String>,
    /// Optional dependencies the resolver intentionally skipped on the
    /// platform that wrote this lockfile (either filtered by
    /// `os`/`cpu`/`libc`, or named in
    /// `pnpm.ignoredOptionalDependencies`). Keyed by importer path,
    /// inner map is name → specifier captured from `package.json` at
    /// resolve time.
    ///
    /// Drift detection uses this to distinguish "user just added a new
    /// optional dep" (which is real drift) from "this optional was
    /// already considered and consciously dropped on this platform"
    /// (which is *not* drift). Without it, every `--frozen-lockfile`
    /// install on a platform that skipped a fixture would hard-fail.
    pub skipped_optional_dependencies: BTreeMap<String, BTreeMap<String, String>>,
    /// Whether this resolve went without an optional dependency that the next install adds,
    /// because the request for it failed. No lockfile records it.
    pub is_unfinished: bool,
    /// What npm's lockfile copies from the `package.json` of each importer, and of a
    /// member it lists without a link to it, by the project's path: its name, version,
    /// license, commands, and every declaration it makes. `importers` keeps one row per
    /// name, the one installed, so a change to a declaration another section replaces
    /// shows only here, like one to any other field. Only the npm reader fills it.
    pub recorded_projects: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// npm's tree, by install path (`node_modules/a`,
    /// `packages/a/node_modules/b/node_modules/c`): which package or link
    /// each `node_modules` entry holds. `packages` keeps one entry per
    /// package and `importers` one row per edge, so neither says where a copy
    /// sits, and Node resolves every import by where things sit. The npm
    /// reader fills it from the lockfile, and an install that writes one
    /// from a fresh resolve fills it from the writer's placement
    /// ([`npm::tree`]); the hoisted linker installs exactly this tree
    /// ([`npm::install_tree`]), and a filter keeps what it reaches as well
    /// as what the graph's edges reach. Empty for every other format.
    pub npm_tree: BTreeMap<String, NpmNode>,
    /// What a resolve took over of the copies in npm's tree
    /// ([`Self::keep_tree`]), by install path, so that the write leaves them
    /// alone. Read them with [`Self::npm_copies`], for a graph with a tree
    /// has them there.
    pub kept_npm_copies: BTreeMap<String, npm::NpmCopy>,
    /// How `bun.lock` says it, for the next write to say it alike.
    pub bun_file: BunFile,
    /// Resolved catalog entries, mirroring pnpm v9's top-level
    /// `catalogs:` block. Outer key is the catalog name (`default` for
    /// the unnamed `catalog:` field in `pnpm-workspace.yaml`); inner key
    /// is the package name. Each entry pairs the original specifier
    /// from the workspace catalog with the version the resolver chose
    /// for it. Round-tripped through the lockfile so drift detection
    /// can fire when a catalog spec changes without re-resolving.
    pub catalogs: BTreeMap<String, BTreeMap<String, CatalogEntry>>,
    /// The header of the `package-lock.json` or `npm-shrinkwrap.json` this was read
    /// from, or is to be written with.
    pub npm_header: NpmHeader,
    /// bun's top-level `configVersion` — a second format counter bun
    /// added alongside `lockfileVersion` to track its own config-
    /// schema changes. Only the bun parser/writer ever touches this;
    /// other formats leave it `None`. Round-tripping the parsed
    /// value keeps the writer from silently downgrading the field
    /// (e.g. from `2` back to `1`) when bun bumps it in a future
    /// release.
    pub bun_config_version: Option<u32>,
    /// The `lockfileVersion` of the `bun.lock` this was read from. Bun keeps it, 1 or
    /// 2. Version 2 has the same content and stricter checks: Bun then refuses a
    /// package that comes from outside the registry without an integrity. Version 3
    /// adds overrides with a parent or a range.
    pub bun_lockfile_version: Option<u32>,
    /// Top-level `patchedDependencies:` block mirrored by bun 1.1+ and
    /// pnpm 9+. Key: selector (`lodash@4.17.21`); value is the relative
    /// patch path for bun/fresh resolution or pnpm's patch-content hash
    /// when parsed from a pnpm lockfile. The pnpm writer resolves paths
    /// to hashes before serializing.
    pub patched_dependencies: BTreeMap<String, String>,
    /// Sidecar of [`Self::patched_dependencies`]: the sha256 hex of
    /// each patch file's contents, keyed by the same selector. pnpm 10
    /// records it as `patchedDependencies.<selector>.hash` and stamps
    /// it into `(patch_hash=<hash>)` dep-path suffixes; a lockfile
    /// that names a patch without the hash plumbing is rejected with
    /// `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`. Entries may be missing for
    /// selectors parsed from hash-less sources (bun.lock, pnpm v8's
    /// bare-path form) — the pnpm writer falls back to the bare-path
    /// form for those instead of inventing a hash.
    pub patched_dependency_hashes: BTreeMap<String, String>,
    /// The files that Yarn 2+ applies on top of the one in [`Self::patched_dependencies`],
    /// in this order. Only a `yarn.lock` has them.
    pub stacked_patches: BTreeMap<String, Vec<String>>,
    /// What the project's `resolutions` ask for and the `yarn.lock` that this was read
    /// from doesn't have. Such an entry was added or changed since Yarn wrote the file.
    pub unlocked_resolutions: Vec<UnlockedResolution>,
    /// Top-level `trustedDependencies:` block (bun) — a package-name
    /// allowlist for lifecycle script execution. A record of what the
    /// projects' `package.json` say, which is where Bun looks when it
    /// decides about a script.
    ///
    /// Kept as a `Vec` (not a set) so bun's original order, which is its
    /// hash table's, round-trips byte-identically. The
    /// parser is responsible for deduping if the source lockfile
    /// carried a duplicate. `None` and an empty list differ: only without a
    /// list does Bun trust its own default names.
    pub trusted_dependencies: Option<Vec<String>>,
    /// Pinned runtimes (pnpm 10.14+ `devEngines.runtime` recording): the
    /// importer that declares them, then the runtime's name (`node`), as
    /// each project of a workspace may pin its own. pnpm models a pinned
    /// runtime as a synthetic importer dep whose specifier/version carry
    /// a `runtime:` prefix plus a `packages:` entry keyed
    /// `<name>@runtime:<version>` holding a `variations` resolution
    /// with one downloadable artifact per platform. aube lifts that
    /// encoding into this typed map on parse and re-emits the pnpm
    /// shape on write (aube-lock.yaml and pnpm-lock.yaml share the
    /// writer). Foreign formats (npm/yarn/bun) have no runtime shape:
    /// their parsers leave this empty and their writers skip it.
    pub runtimes: BTreeMap<String, BTreeMap<String, RuntimePin>>,
    /// Top-level lockfile fields that aren't explicitly modeled on
    /// `LockfileGraph`. Populated by per-format parsers on best-effort
    /// basis so the writer can re-emit blocks a future lockfile
    /// version might add (or ones we haven't promoted to typed fields
    /// yet) without silently stripping them on round-trip. Each
    /// parser/writer is responsible for emitting values in its
    /// format's native serialization.
    pub extra_fields: BTreeMap<String, serde_json::Value>,
    /// Per-workspace-importer extras keyed by importer path (`"."` for
    /// the root). Stores anything in the
    /// workspace entry the typed model doesn't capture so a parse/
    /// write cycle doesn't drop fields the user (or bun) wrote there.
    /// Of a pnpm lockfile, a project's `dependenciesMeta`, `linkDirectory`
    /// and `publishDirectory`.
    pub workspace_extra_fields: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// The peers each importer of a Bun project requires in its `package.json`, with
    /// their ranges. Bun installs them in production too, whichever section gives them
    /// a version.
    pub required_peers: BTreeMap<String, BTreeMap<String, String>>,
}

/// What an npm lockfile says of itself, beside its entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NpmHeader {
    /// npm keeps the version of the file it finds. From 12 on it raises that to 4 for a
    /// project with `packageExtensions` or patches.
    pub lockfile_version: Option<u32>,
    /// The `name` and `version` above the entries. At version 4 npm leaves them as they
    /// are, and out of a file it begins.
    pub name: Option<String>,
    pub version: Option<String>,
    /// [`npm_package_extensions_hash`] of the rules the packages were resolved with.
    /// Without them `None`, like every resolve for another package manager.
    pub package_extensions_hash: Option<String>,
}

/// A workspace member with an entry in an npm lockfile, or a place in an installed
/// tree, that is a registry package's. Nub 0.11.5 to 0.11.7 wrote the entry when a
/// package's peer resolved to the member, and installed the package from it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnlinkedMember {
    pub name: String,
    /// The registry package's, which can be one the member had before.
    pub version: String,
    /// The member's directory in the project.
    pub dir: String,
}

/// One entry in a lockfile catalog: the workspace-declared range and the
/// resolved version. Mirrors pnpm v9's `catalogs:` block exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub specifier: String,
    pub version: String,
}

/// A pinned runtime (Node.js) recorded in the lockfile. Mirrors pnpm
/// 10.14+'s `devEngines.runtime` encoding: the manifest's requested
/// range plus the exact resolved version, and one downloadable
/// artifact per supported platform so any machine reading the
/// lockfile can fetch the same release without re-resolving.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimePin {
    /// The requested range from `devEngines.runtime.version`, without
    /// the `runtime:` prefix pnpm adds in the importer entry
    /// (`"^24.4.0"`).
    pub specifier: String,
    /// Exact resolved version (`"24.4.1"`).
    pub version: String,
    /// Whether the importer entry sits under `devDependencies`
    /// (devEngines-sourced pins do; pnpm only emits this form today).
    pub dev: bool,
    /// `hasBin` flag on the packages entry — always true for real
    /// runtime pins; round-tripped for byte fidelity.
    pub has_bin: bool,
    /// Per-platform artifacts from the `variations` resolution.
    pub variants: Vec<RuntimeVariant>,
}

impl RuntimePin {
    /// The variant whose target list matches `(os, cpu, libc)`. `libc`
    /// follows pnpm's convention: `Some("musl")` matches only
    /// musl-tagged targets; `None` matches targets without a libc tag.
    pub fn variant_for(&self, os: &str, cpu: &str, libc: Option<&str>) -> Option<&RuntimeVariant> {
        self.variants.iter().find(|v| {
            v.targets
                .iter()
                .any(|t| t.os == os && t.cpu == cpu && t.libc.as_deref() == libc)
        })
    }
}

/// One platform-specific artifact inside a runtime pin's `variations`
/// resolution. Field set mirrors pnpm's `BinaryResolution` +
/// `PlatformAssetResolution` pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeVariant {
    /// Platforms this artifact serves (usually exactly one).
    pub targets: Vec<RuntimeTarget>,
    /// `"tarball"` or `"zip"`.
    pub archive: String,
    /// Download URL for the artifact.
    pub url: String,
    /// SRI integrity (`sha256-<base64>` — Node publishes SHA-256
    /// checksums for release artifacts).
    pub integrity: String,
    /// Executable map. pnpm writes either a bare string (`bin/node`,
    /// meaning the `node` bin) or a `name → path` map; both parse into
    /// this struct and the original shape round-trips via
    /// [`Self::bin_is_bare_string`].
    pub bin: BTreeMap<String, String>,
    /// True when the source lockfile wrote `bin:` as a bare string;
    /// preserved so a parse/write cycle stays byte-identical.
    pub bin_is_bare_string: bool,
    /// Top-level directory to strip when extracting (pnpm sets this on
    /// zip archives, whose entries are rooted at
    /// `node-v<V>-win-<arch>/`).
    pub prefix: Option<String>,
}

/// One `(os, cpu, libc)` triple a runtime variant targets. Values use
/// Node's `process.platform` / `process.arch` vocabulary (`win32`,
/// `darwin`, `linux`; `x64`, `arm64`), with `libc: Some("musl")` only
/// on musl builds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeTarget {
    pub os: String,
    pub cpu: String,
    pub libc: Option<String>,
}

/// Per-graph settings that mirror pnpm v9's `settings:` header.
/// Extend as more knobs become round-trip-aware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockfileSettings {
    /// pnpm's `auto-install-peers` — when false the resolver leaves
    /// unmet peers alone (just warns) instead of dragging them in.
    pub auto_install_peers: bool,
    /// pnpm's `exclude-links-from-lockfile` — not yet honored by aube
    /// but round-tripped for lockfile compatibility.
    pub exclude_links_from_lockfile: bool,
    /// pnpm's `dedupePeers`: peer suffixes name each peer without its own peers.
    /// pnpm refuses a frozen install when the lockfile and the project disagree.
    pub dedupe_peers: bool,
    /// pnpm 12's `addMissingPeerTypes`: each package has an optional peer on the types of
    /// its peers. Compared as `dedupe_peers` is.
    pub add_missing_peer_types: bool,
    /// pnpm's `peersSuffixMaxLength`: a longer peer suffix is written as a hash.
    /// Compared as `dedupe_peers` is.
    pub peers_suffix_max_length: u64,
    /// pnpm's `injectWorkspacePackages`: a project gets a copy of another one it
    /// depends on, with peers of its own, where the two would differ. Compared as
    /// `dedupe_peers` is. This engine always links the projects, so
    /// `write_lockfile_with` says when the header keeps the line.
    pub inject_workspace_packages: bool,
    /// What pnpm 12 adds under `lockfile.includeResolutionSettings`, all of it or
    /// nothing. With that on, pnpm refuses a frozen install when one differs.
    pub resolution: Option<ResolutionSettings>,
    /// pnpm's `lockfile-include-tarball-url` — when true the writer
    /// emits the full registry tarball URL in each package's
    /// `resolution.tarball:` field alongside `integrity:`. Makes the
    /// lockfile self-contained so air-gapped installs don't need to
    /// derive the URL from `.npmrc`. Round-tripped through the
    /// `settings:` header so it survives parse/write cycles without
    /// re-reading `.npmrc`.
    pub lockfile_include_tarball_url: bool,
}

impl Default for LockfileSettings {
    fn default() -> Self {
        Self {
            auto_install_peers: true,
            exclude_links_from_lockfile: false,
            dedupe_peers: false,
            add_missing_peer_types: false,
            peers_suffix_max_length: 1000,
            inject_workspace_packages: false,
            resolution: None,
            lockfile_include_tarball_url: false,
        }
    }
}

/// See [`LockfileSettings::resolution`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolutionSettings {
    /// Recorded for pnpm alone, which then dedupes on every resolve.
    pub auto_dedupe: bool,
    /// Recorded for pnpm alone, as nothing here makes copies of a project.
    pub dedupe_injected_deps: bool,
    pub dedupe_peer_dependents: bool,
    /// `linkWorkspacePackages`.
    pub plain_ranges: PlainRanges,
}

/// A direct dependency of a workspace importer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectDep {
    pub name: String,
    /// The dep_path key in the lockfile (e.g., "is-odd@3.0.1")
    pub dep_path: String,
    pub dep_type: DepType,
    /// The specifier as written in package.json at the time the lockfile was
    /// generated (e.g., `"^4.17.0"`). Used by drift detection to compare against
    /// the current manifest. Populated by formats that record it
    /// (pnpm importers and npm root/workspace package entries).
    pub specifier: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DepType {
    Production,
    Dev,
    Optional,
}

impl From<DepType> for Section {
    fn from(section: DepType) -> Self {
        match section {
            DepType::Production => Self::Prod,
            DepType::Dev => Self::Dev,
            DepType::Optional => Self::Optional,
        }
    }
}

/// Which section a name declared in several of a project's dependency
/// sections is installed from. A name counted twice would get two
/// `DirectDep` rows, and the linker's parallel step 2 would race to create
/// the same `node_modules/<name>` symlink from two tasks, producing an
/// `EEXIST` on the loser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SectionPrecedence {
    /// pnpm's `getWantedDependencies`: `optionalDependencies`, then
    /// `dependencies`, then `devDependencies`. Optional outranks the rest for
    /// the reason `aube_registry::drop_optional_overlap` gives, so a name in
    /// `ignoredOptionalDependencies` gets no edge even when `dependencies`
    /// lists it too, as pnpm's optional-dependency remover deletes it from
    /// both.
    #[default]
    Pnpm,
    /// npm's: Arborist loads a project's `dependencies`, then its
    /// `optionalDependencies`, then its `devDependencies`, each replacing the
    /// edge of the same name, so `devDependencies` wins, then
    /// `optionalDependencies` (measured, npm 11.20, for the root, a member
    /// and a linked directory alike).
    Npm,
    /// Yarn 1's `cleanDependencies`: pnpm's order of sections, but under the
    /// first range in that order that is neither empty nor `*`, wherever it
    /// was written (measured, 1.22.22). typescript-eslint v6's website-eslint
    /// declares a package at 6.0.0 and as a 5.62.0 dev dependency, and its
    /// yarn.lock holds only 6.0.0.
    Yarn1,
    /// Yarn 2 and later: pnpm's order of sections, under the range npm's order
    /// picks, `devDependencies` then `optionalDependencies` then
    /// `dependencies`, `*` included (measured, 4.9.1). A production install
    /// re-resolves the `dependencies` range, which a lockfile cannot record.
    YarnBerry,
    /// Bun's for the root: that of Yarn 2 and later, without the declaration that
    /// [`replaced_by_optional`] names (measured, 1.5.0). A workspace project keeps
    /// all of its declarations: see [`SectionPrecedence::for_importer`].
    Bun,
}

impl SectionPrecedence {
    /// The precedence of the package manager that writes `kind`.
    pub fn of(kind: LockfileKind) -> Self {
        match kind {
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap => Self::Npm,
            LockfileKind::Yarn => Self::Yarn1,
            LockfileKind::YarnBerry => Self::YarnBerry,
            LockfileKind::Bun => Self::Bun,
            LockfileKind::Aube | LockfileKind::Pnpm => Self::Pnpm,
        }
    }

    /// The precedence for the project at `importer_path`.
    pub fn for_importer(self, importer_path: &str) -> Self {
        match self {
            Self::Bun if importer_path != "." => Self::YarnBerry,
            _ => self,
        }
    }
}

/// Whether Bun drops the root's declaration of `name` in `section`: one in
/// `optionalDependencies` replaces the first of `dependencies` and
/// `devDependencies` that has the name, and bun.lock has no row for it.
pub(crate) fn replaced_by_optional(
    manifest: &aube_manifest::PackageJson,
    name: &str,
    section: DepType,
) -> bool {
    manifest.optional_dependencies.contains_key(name)
        && match section {
            DepType::Production => true,
            DepType::Dev => !manifest.dependencies.contains_key(name),
            DepType::Optional => false,
        }
}

/// The section whose range `name` gets when `precedence` installs it from
/// `section`.
pub fn range_section(
    manifest: &aube_manifest::PackageJson,
    precedence: SectionPrecedence,
    name: &str,
    section: DepType,
) -> DepType {
    use DepType::{Dev, Optional, Production};
    let (order, skip_unversioned) = match precedence {
        SectionPrecedence::Pnpm | SectionPrecedence::Npm => return section,
        SectionPrecedence::Yarn1 => ([Optional, Production, Dev], true),
        SectionPrecedence::YarnBerry | SectionPrecedence::Bun => {
            ([Dev, Optional, Production], false)
        }
    };
    let counts = |candidate: &DepType| {
        let range = declarations_in(manifest, *candidate).get(name);
        range.is_some_and(|range| !skip_unversioned || (!range.is_empty() && range != "*"))
            && !(precedence == SectionPrecedence::Bun
                && replaced_by_optional(manifest, name, *candidate))
    };
    order.into_iter().find(counts).unwrap_or(section)
}

fn declarations_in(
    manifest: &aube_manifest::PackageJson,
    section: DepType,
) -> &BTreeMap<String, String> {
    match section {
        DepType::Production => &manifest.dependencies,
        DepType::Dev => &manifest.dev_dependencies,
        DepType::Optional => &manifest.optional_dependencies,
    }
}

/// What `manifests`, the projects of a Bun workspace, give
/// [`LockfileGraph::required_peers`].
pub fn required_peers(
    manifests: &[(String, aube_manifest::PackageJson)],
) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut required = BTreeMap::new();
    for (importer, manifest) in manifests {
        let peers = manifest.non_optional_peer_dependencies();
        let peers: BTreeMap<_, _> = peers.map(|(n, r)| (n.clone(), r.clone())).collect();
        if !peers.is_empty() {
            required.insert(importer.clone(), peers);
        }
    }
    required
}

/// One dependency [`declared_dependencies`] installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declaration<'m> {
    pub name: &'m String,
    pub range: &'m String,
    /// The section that declares it.
    pub section: DepType,
    /// The section it is installed as: `section`, but production for npm's
    /// root link to a workspace member.
    pub dep_type: DepType,
}

/// The dependencies `manifest` declares, each name once, from the section
/// `precedence` installs it from and under the range of its [`range_section`].
///
/// npm never reads a `dependencies` entry that `optionalDependencies` also
/// names ([`npm_reads_dependency`]). Under npm's precedence a name
/// `is_workspace_member` accepts is the root's link to that member: Arborist
/// gives the root a `workspace` edge for every member, and no declaration of
/// the name replaces it, so it is installed in every mode, `--omit=dev`
/// included. It counts once, as a production dependency, from the section
/// npm records for it: `optionalDependencies`, else `dependencies`, else
/// `devDependencies`. Pass `|_| false` for any other importer.
pub fn declared_dependencies<'m>(
    manifest: &'m aube_manifest::PackageJson,
    ignored_optional_dependencies: &'m BTreeSet<String>,
    precedence: SectionPrecedence,
    is_workspace_member: impl Fn(&str) -> bool + Copy + 'm,
) -> impl Iterator<Item = Declaration<'m>> + 'm {
    let npm = precedence == SectionPrecedence::Npm;
    let range = move |name: &str, own: &'m String, section: DepType| -> &'m String {
        let section = range_section(manifest, precedence, name, section);
        declarations_in(manifest, section).get(name).unwrap_or(own)
    };
    let member = move |name: &str| npm && is_workspace_member(name);
    let in_production = move |name: &str| {
        if npm {
            npm_reads_dependency(manifest, name)
        } else {
            manifest.dependencies.contains_key(name)
        }
    };
    let in_optional = move |name: &str| manifest.optional_dependencies.contains_key(name);
    let in_dev = move |name: &str| npm && manifest.dev_dependencies.contains_key(name);
    let as_member = move |name: &str, section: DepType| {
        if member(name) {
            DepType::Production
        } else {
            section
        }
    };
    let production = manifest
        .dependencies
        .iter()
        .filter(move |(name, _)| {
            in_production(name.as_str())
                && (member(name.as_str())
                    || (!in_optional(name.as_str()) && !in_dev(name.as_str())))
        })
        .map(move |(name, own)| {
            (
                name,
                range(name, own, DepType::Production),
                DepType::Production,
            )
        });
    let dev = manifest
        .dev_dependencies
        .iter()
        .filter(move |(name, _)| {
            if member(name.as_str()) {
                !in_production(name.as_str()) && !in_optional(name.as_str())
            } else {
                npm || if in_optional(name.as_str()) {
                    ignored_optional_dependencies.matches_name(name)
                } else {
                    !in_production(name.as_str())
                }
            }
        })
        .map(move |(name, own)| (name, range(name, own, DepType::Dev), DepType::Dev));
    let optional = manifest
        .optional_dependencies
        .iter()
        .filter(move |(name, _)| {
            if member(name.as_str()) {
                !in_production(name.as_str())
            } else {
                !ignored_optional_dependencies.matches_name(name) && !in_dev(name.as_str())
            }
        })
        .map(move |(name, own)| {
            let range = range(name, own, DepType::Optional);
            (name, range, DepType::Optional)
        });
    production
        .chain(dev)
        .chain(optional)
        .map(move |(name, range, section)| Declaration {
            name,
            range,
            section,
            dep_type: as_member(name.as_str(), section),
        })
}

/// Whether npm reads `manifest`'s `dependencies` entry for `name`. npm's
/// manifest normalization (`optionalDedupe` in `@npmcli/package-json`)
/// deletes one that `optionalDependencies` also names before anything reads
/// the manifest, so nothing installs from it and npm's lockfile never
/// records it.
pub(crate) fn npm_reads_dependency(manifest: &aube_manifest::PackageJson, name: &str) -> bool {
    manifest.dependencies.contains_key(name) && !manifest.optional_dependencies.contains_key(name)
}

/// Render a `DepType` as the matching `package.json` field name
/// (`dependencies` / `devDependencies` / `optionalDependencies`).
/// Single source of truth so drift diagnostics, install summaries,
/// the `outdated` / `why` / `deprecations` renderers, and the
/// `outdated --json` shape all agree on the spelling.
pub fn dep_type_label(dt: DepType) -> &'static str {
    match dt {
        DepType::Production => "dependencies",
        DepType::Dev => "devDependencies",
        DepType::Optional => "optionalDependencies",
    }
}

/// Render a project-root-relative directory as a `link:` target
/// relative to the consuming importer, the way pnpm writes importer
/// `version:` values (`packages/app` → `packages/core` renders as
/// `../core`; the root importer keeps `packages/core` as-is). Pure
/// lexical computation over `/`-separated components — both inputs are
/// normalized root-relative paths, so no filesystem access is needed.
///
/// Shared by the pnpm writer and the resolver's `workspace:` alias
/// rewrite, which has to synthesize the same importer-relative target
/// the writer would later render.
///
/// An absolute target stays. It has no relative path from another Windows drive.
pub fn link_from_importer(importer_path: &str, target_posix: &str) -> String {
    if importer_path == "." || std::path::Path::new(target_posix).has_root() {
        return target_posix.to_string();
    }
    let from: Vec<&str> = importer_path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let to: Vec<&str> = target_posix
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<&str> = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

/// A lockfile entry whose dependency source the reader can't resolve,
/// recorded by a format reader's classifier under the `strict_unsupported_source`
/// embedder profile instead of silently dropping it (yarn-berry) or
/// reclassifying it to a registry `name@version` that 404s at fetch
/// (yarn-classic / bun). Resolved to a fatal or a warn at the edge sites
/// (where dep-type is known) by [`resolve_dep_spec`].
#[derive(Debug, Clone)]
pub(crate) struct UnsupportedSpec {
    /// The dependency name (for the optional-skip warning).
    pub name: String,
    /// A human-readable entry identifier (for the fatal message), e.g. the
    /// resolution/spec string `foo@user/repo#abc`.
    pub key: String,
    /// The unsupported protocol token (`git`, `jsr`, `exec`, …).
    pub protocol: String,
}

/// The `<token>:` protocol prefix of a version tail, if it carries one.
///
/// A registry pin is an exact semver version, which can never contain a
/// `:`, so a protocol-shaped tail marks a NON-registry source —
/// `github:owner/repo#sha`, `git+ssh://…`, `file:./vendor`,
/// `https://…/pkg.tgz`, `workspace:*`. Every non-registry branch of the
/// bun reader's `classify_bun_ident` records that whole tail verbatim as
/// [`LockedPackage::version`], so the same predicate answers two
/// questions: whether a lockfile ident is resolvable as a registry pin,
/// and whether a `patchedDependencies` selector is a source identity
/// rather than a malformed semver range.
///
/// Deliberately narrow — the token must start with a letter and hold
/// only `[A-Za-z0-9+.-]` — so a typo like `^^1:2` is not read as a
/// protocol and keeps erroring where it should.
pub(crate) fn version_protocol(raw_version: &str) -> Option<&str> {
    let token = &raw_version[..raw_version.find(':')?];
    let mut chars = token.chars();
    if !chars.next()?.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .then_some(token)
}

/// Resolve a dependency `spec` against the lockfile's `spec → dep_path`
/// index, applying the abort-eagerly policy for specs a classifier
/// recorded as an [`UnsupportedSpec`]. Returns the resolved dep_path,
/// `None` when the spec is genuinely absent OR an OPTIONAL unsupported
/// source (warned + skipped, matching the incumbent's tolerance of a
/// missing optional), or `Err(UnsupportedSource)` for a NON-optional
/// unsupported source — the eager, pre-mutation plan-time refusal. The
/// `unsupported` map is empty unless the active embedder set
/// `strict_unsupported_source`, so for standalone aube this is a plain
/// index lookup with the historical drop/reclassify behavior preserved
/// upstream of it.
pub(crate) fn resolve_dep_spec(
    spec: &str,
    optional: bool,
    spec_to_dep_path: &BTreeMap<String, String>,
    unsupported: &BTreeMap<String, UnsupportedSpec>,
    path: &std::path::Path,
) -> Result<Option<String>, Error> {
    if let Some(dep_path) = spec_to_dep_path.get(spec) {
        return Ok(Some(dep_path.clone()));
    }
    let Some(u) = unsupported.get(spec) else {
        return Ok(None);
    };
    unsupported_edge(u, optional, path)?;
    Ok(None)
}

/// Apply the abort-eagerly policy to an edge that resolved to an
/// [`UnsupportedSpec`], once the edge's optionality is known: warn + skip
/// for an OPTIONAL edge (`Ok`, matching the incumbent's tolerance of a
/// missing optional), `Err(UnsupportedSource)` for a non-optional one —
/// the eager, pre-mutation plan-time refusal. Shared by the yarn readers'
/// spec-keyed resolution ([`resolve_dep_spec`]) and the bun reader's
/// by-name nested-key walk, so the warning code and message stay
/// identical across formats.
pub(crate) fn unsupported_edge(
    u: &UnsupportedSpec,
    optional: bool,
    path: &std::path::Path,
) -> Result<(), Error> {
    if optional {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_UNSUPPORTED_SOURCE,
            "optional dependency `{}` uses the unsupported `{}` source — skipping it (the install continues)",
            u.name,
            u.protocol,
        );
        Ok(())
    } else {
        Err(Error::unsupported_source(path, &u.key, &u.protocol))
    }
}

/// How a package declared `bundledDependencies` beyond the names
/// [`LockedPackage::bundled_dependencies`] lists. pnpm records the declared
/// value on the `packages:` entry: `true`, or an empty list (pnpm before
/// 11.19.0).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BundledDeclaration {
    /// The names, or nothing when there are none.
    #[default]
    Names,
    /// `true`: every dependency.
    All,
    /// `[]`.
    Empty,
}

impl BundledDeclaration {
    pub fn of(declared: Option<&aube_manifest::BundledDependencies>) -> Self {
        match declared {
            Some(
                aube_manifest::BundledDependencies::All(true)
                | aube_manifest::BundledDependencies::Every(_),
            ) => Self::All,
            Some(aube_manifest::BundledDependencies::List(names)) if names.is_empty() => {
                Self::Empty
            }
            _ => Self::Names,
        }
    }
}

/// A single resolved package in the lockfile.
///
/// The `dependencies` map keys are dep names and values are the dependency's
/// dep_path *tail* — i.e. the string that follows `<name>@`. For a plain
/// package this is just the version (`"4.17.21"`); for a package with its
/// own peer context it includes the suffix (`"18.2.0(prop-types@15.8.1)"`).
/// Combining the key with its value reproduces the full dep_path (which is
/// also the key in `LockfileGraph.packages`).
#[derive(Debug, Clone, Default)]
pub struct LockedPackage {
    /// Package name (e.g., "lodash")
    pub name: String,
    /// Exact resolved version (e.g., "4.17.21")
    pub version: String,
    /// Integrity hash (e.g., "sha512-...")
    pub integrity: Option<String>,
    /// Dependencies of this package (name -> dep_path tail, see struct docs)
    pub dependencies: BTreeMap<String, String>,
    /// Optional dependency edges for this package. Active optional edges are
    /// also mirrored in `dependencies` so graph walks and the linker continue
    /// to see them; this separate map lets platform filtering prune optional
    /// edges without touching regular dependencies.
    pub optional_dependencies: BTreeMap<String, String>,
    /// Peer dependency ranges as *declared* by the package (from its
    /// package.json / packument). These are the constraints; the resolved
    /// versions live in `dependencies` after the peer-context pass runs.
    pub peer_dependencies: BTreeMap<String, String>,
    /// `peerDependenciesMeta` entries, keyed by peer name.
    pub peer_dependencies_meta: BTreeMap<String, PeerDepMeta>,
    /// Peers named only in `peerDependenciesMeta`, which the resolver lists in
    /// `peer_dependencies` with a `*` range as pnpm does. pnpm 9 and 10 never
    /// hoist one of these to supply it. Empty for a package read back from a
    /// lockfile, which records both kinds alike.
    pub meta_only_peers: BTreeSet<String>,
    /// The peer sections as the package's own manifest declares them, kept by
    /// a resolve where its view above differs: a meta-only peer's `*`, or a
    /// peer a repair added (`packageExtensions`, the compatibility database,
    /// a `readPackage` hook). npm's lockfile copies the manifest; pnpm's
    /// records the repaired package. Read through
    /// [`Self::manifest_peer_dependencies`].
    pub manifest_peers: Option<Box<ManifestPeers>>,
    /// The dep_path key used in the lockfile. For packages with resolved
    /// peer contexts this includes the suffix, e.g.
    /// `"styled-components@6.1.0(react@18.2.0)"`.
    pub dep_path: String,
    /// Set for non-registry packages (those installed via `file:` or
    /// `link:` specifiers). `None` for the common case of a package
    /// resolved from an npm registry, where `integrity` is the full
    /// record of where the bits came from.
    pub local_source: Option<LocalSource>,
    /// `os` / `cpu` / `libc` from the package's manifest. Used by the
    /// resolver to filter optional deps that can't run on the current
    /// (or user-overridden) platform. Empty lists mean no constraint.
    pub os: PlatformList,
    pub cpu: PlatformList,
    pub libc: PlatformList,
    /// Names listed in the package's own `bundledDependencies`. The
    /// tarball should ship these inside its `node_modules/`, so a fresh
    /// resolve neither fetches nor recurses into them, but it can lack
    /// them: [`Self::lists_as_bundled`] and [`Self::ships`] tell the two
    /// apart. An empty Vec means "no bundled deps"; `None` is kept as a
    /// distinct value only inside the resolver and collapsed to empty
    /// here because the lockfile round-trip doesn't need to preserve
    /// the "unset" vs "empty list" distinction.
    pub bundled_dependencies: Vec<String>,
    /// How the package declared `bundledDependencies`, where
    /// `bundled_dependencies` cannot say it.
    pub bundled_dependencies_declared: BundledDeclaration,
    /// Full registry tarball URL for registry-sourced packages. Only
    /// populated when `LockfileSettings::lockfile_include_tarball_url`
    /// is active on this graph; otherwise `None` and the lockfile
    /// writer derives the URL at fetch time from the configured
    /// registry. `local_source`-backed packages (file:, link:, git:,
    /// remote tarball) already carry their own URL via `LocalSource`
    /// and don't populate this field.
    pub tarball_url: Option<String>,
    /// pnpm `resolution.gitHosted` for registry-keyed packages. Remote
    /// tarball sources carry the same flag on `RemoteTarballSource`,
    /// but registry entries keep `local_source: None`, so this field
    /// preserves third-party pnpm lockfiles that mark registry-shaped
    /// tarballs as hosted git.
    pub registry_git_hosted: bool,
    /// Write-time signal: always emit `resolution.tarball` for this package
    /// because its resolved registry host is NOT what `.npmrc`/config would
    /// derive (a pnpm `namedRegistries` alias routed it to a different host).
    /// The default writer omits `tarball` for registry packages whose URL has
    /// the derivable `/-/<name>-<ver>.tgz` shape and reconstructs it from the
    /// configured registry at install time — but that reconstruction uses the
    /// DEFAULT registry and would 404 for a named-registry package, so a frozen
    /// install must read the persisted URL. Set by the resolver's finalize pass
    /// (which has the registry config to compare hosts); `false` for standalone
    /// aube and every config-derivable registry/scoped-registry package, so the
    /// lockfile output is unchanged there. Not itself a lockfile field — it is
    /// re-derived on every resolve, and a package that lands with it set simply
    /// writes the `tarball` it already carries.
    pub force_tarball_url: bool,
    /// For npm-alias deps (`"h3-v2": "npm:h3@2.0.1-rc.20"`): the real
    /// package name on the registry (`"h3"`). `None` means the entry
    /// is not aliased and `name` already holds the registry name.
    ///
    /// Install semantics when `Some(real)`:
    /// - `name` is the *alias* — that's the folder under `node_modules/`,
    ///   the symlink name for transitive deps, and the key every package
    ///   that declares this dep refers to.
    /// - `alias_of` is the real package name used for tarball URL lookup,
    ///   store index keying, and packument fetches.
    /// - `version` is the real resolved version.
    ///
    /// `registry_name()` returns the right name for registry IO; every
    /// call site that talks to the registry or the CAS uses that helper.
    pub alias_of: Option<String>,
    /// Yarn berry's `checksum:` field, preserved verbatim when parsing a
    /// yarn 2+ lockfile (e.g. `"10c0/<blake2b-hex>"`). The format is
    /// yarn-specific — it uses a yarn-chosen hash family prefixed with
    /// the `cacheKey` that produced it — and doesn't share a hash
    /// algorithm with `integrity` (sha-512). When re-emitting a yarn
    /// berry lockfile we write this field back as-is; packages that
    /// didn't come through a berry parse (e.g. freshly-resolved entries
    /// in a new install) leave this `None` and the writer omits the
    /// `checksum:` field, which berry tolerates at the default
    /// `checksumBehavior: throw` when the cache is fresh.
    pub yarn_checksum: Option<String>,
    /// Where Yarn 2 and later found the archive, which their lockfile tells only of a
    /// package that its registry doesn't keep at the usual address (`__archiveUrl`).
    /// No install follows it, as nothing beside it says what the archive has to be:
    /// it is the sign that the registry has to be asked.
    pub yarn_archive_url: Option<String>,
    /// The third element of a git entry in `bun.lock`, bun's name for its copy of
    /// the repository. For a GitHub archive it is the root folder, which has the
    /// owner's and the repository's present names, however the specifier spells them.
    pub bun_git_tag: Option<String>,
    /// What this package's tarball ships, as `bun.lock` records it. The writer puts it
    /// back, and what goes over dependencies by name passes it by ([`Self::ships`]). It
    /// takes nothing out of an install: a Nub before this field marked other copies of
    /// such a package too.
    pub bun_bundled: Vec<BunBundled>,
    /// Set on a package keyed by its source whose own version the lockfile
    /// leaves out. [`Self::version`] is then a stand-in, a reader's or Yarn's:
    /// read it through [`Self::recorded_version`] where the package's own is
    /// meant. An address there has no credentials, since versions are printed
    /// and saved: [`Self::local_source`] has the whole one.
    pub version_unrecorded: bool,
    /// `engines:` from the package's manifest, as declared: npm's lockfile
    /// copies it verbatim, a legacy array included, and pnpm's writes the
    /// string ranges of the object form (`engines: {node: '>=8'}`).
    pub engines: aube_manifest::Engines,
    /// `bin:` map from the package's manifest, normalized to
    /// `name → path`. An empty map means "no bins declared".
    ///
    /// pnpm-style writers derive `hasBin: true` from
    /// `!bin.is_empty()` (they don't preserve the names/paths); bun's
    /// format emits the full map on the package's meta block. Keeping
    /// the map here lets both writers render byte-identical output
    /// without an extra tarball-level re-parse.
    pub bin: BTreeMap<String, String>,
    /// Dependency ranges as declared in this package's own
    /// `package.json` — keyed by dep name, values are the raw
    /// specifiers (`"^4.1.0"`, `"~1.1.4"`, `"workspace:*"`, …).
    ///
    /// Distinct from [`Self::dependencies`], which stores the
    /// *resolved* dep_path tail (`"4.3.0"`). npm / yarn / bun
    /// lockfiles preserve the declared ranges on every nested
    /// package entry — rewriting them to the resolved pins is the
    /// biggest source of round-trip churn against those formats. This
    /// map lets writers emit the declared range when available and
    /// fall back to the resolved pin otherwise (e.g. when the source
    /// lockfile was pnpm, whose `snapshots:` only carries pins).
    ///
    /// A name missing here falls back to its pin. Covers production *and*
    /// optional dependencies in one map since a package can't declare the
    /// same name twice across those sections. Whether an empty map means
    /// "declares nothing" or "unknown" is [`Self::declared_dependencies_known`].
    pub declared_dependencies: BTreeMap<String, String>,
    /// Whether [`Self::declared_dependencies`] was filled from a source
    /// that records declared ranges (a packument, or an npm / yarn / bun
    /// lockfile). The pnpm and nub.lock readers leave it `false`. Writers
    /// that drop a peer-only edge need it to tell a package that declares
    /// no dependencies from one whose declarations were never recorded.
    pub declared_dependencies_known: bool,
    /// The names in [`Self::declared_dependencies`] the package declares
    /// under `optionalDependencies`. An edge says which section a resolved
    /// dependency came from; npm needs it too for one no edge reaches, a
    /// bundled one.
    pub declared_optional: BTreeSet<String>,
    /// The names in [`Self::declared_optional`] that this resolve went without because their
    /// request failed. npm lists them, so that a later install sees what is missing.
    pub unfetched_optional: BTreeSet<String>,
    /// Package's `license` as npm's lockfile records it (an old
    /// `{type, url}` object becomes its `type`; a list of licenses is kept
    /// whole), with [`aube_manifest::License::summary`] for reports. pnpm /
    /// yarn / bun don't record licenses and leave it unset on parse.
    pub license: aube_manifest::License,
    /// Package's `funding:` as npm's lockfile records it (a URL string
    /// becomes `{url: …}`; an object or an array of sponsors is kept
    /// whole). Only npm's lockfile carries it.
    pub funding: aube_manifest::Funding,
    /// What only npm's lockfile records of the package's manifest
    /// (`workspaces`, `acceptDependencies`), as declared.
    pub npm_only: aube_manifest::NpmOnly,
    /// pnpm `snapshots:` `optional: true` flag, marking a package
    /// reachable only through optional edges (typically platform-
    /// specific binaries like `@reflink/reflink-darwin-arm64`). pnpm
    /// uses this on the next install to decide whether the entry
    /// should be skipped on a non-matching platform; dropping it on
    /// round-trip would let pnpm treat the package as required.
    /// Always `false` outside the pnpm parse/write path.
    pub optional: bool,
    /// pnpm `snapshots:` `transitivePeerDependencies:` list — peer
    /// names that bubble up transitively through this package. pnpm
    /// reads it during hoisting and as a resolver staleness signal
    /// (`resolveDependencies.ts`'s non-zero-length check); a missing
    /// list looks like a graph change and triggers needless re-
    /// resolution on the next pnpm install. Empty outside the pnpm
    /// parse/write path. Fresh resolves leave this empty too — pnpm
    /// recomputes it from the graph during `resolvePeers` when needed.
    pub transitive_peer_dependencies: Vec<String>,
    /// Per-package-meta extras preserved verbatim from the source
    /// lockfile. Captures fields the typed model doesn't yet cover
    /// (bun's `optionalPeers` and anything a future lockfile bump
    /// adds) so a parse/write cycle doesn't drop them. Each format's
    /// writer re-emits what makes sense there — bun inlines the extras
    /// back on the package-entry meta object, pnpm / yarn / npm
    /// currently ignore them.
    pub extra_meta: BTreeMap<String, serde_json::Value>,
    /// The package declares a `preinstall`, `install` or `postinstall`
    /// script, or its registry says it has one (`hasInstallScript`). npm's
    /// and bun's lockfiles record it; pnpm's does not.
    pub has_install_script: bool,
    /// A non-registry package declares a `prepare`-family script, which
    /// bun's lockfile also records as `hasInstallScript`.
    pub has_prepare_script: bool,
    /// npm `hasShrinkwrap: true` — set when the package ships its own
    /// `npm-shrinkwrap.json`. Verbatim round-trip; `false` elsewhere.
    pub has_shrinkwrap: bool,
    /// npm `inBundle: true` — set when the package ships inside another
    /// package's tarball. Verbatim round-trip; `false` elsewhere.
    pub in_bundle: bool,
    /// What this package's tarball ships under `node_modules/` for its
    /// `bundled_dependencies`, as npm's lockfile records it. The resolver
    /// never reaches these packages; the installer reads them from the
    /// tarball and the npm reader from the lockfile, and only npm's writer
    /// emits them, beneath wherever this package lands. `None` where neither
    /// has been read. npm records none for a package that it hasn't unpacked
    /// or whose tarball lacks what the manifest lists.
    pub bundled_packages: Option<Vec<BundledPackage>>,
    /// npm `deprecated: "<message>"` — the registry's deprecation
    /// message, copied onto the lock so a later install can warn
    /// offline. Verbatim round-trip; `None` elsewhere.
    pub deprecated: Option<String>,
    /// What the `packageExtensions` of an npm or Bun project added to the package. It is in
    /// [`Self::declared_dependencies`] and the peers like the rest, as in those lockfiles.
    pub applied_extension: Option<Box<AppliedExtension>>,
    /// The patch that an npm project applies to the package. Only npm's lockfile has it here,
    /// from npm 12 on. The others list the project's patches by their keys.
    pub npm_patch: Option<Box<NpmPatch>>,
}

/// npm's `patched`: what it checks a patch by before it installs the lockfile.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NpmPatch {
    /// As the project's `patchedDependencies` has it.
    pub path: String,
    /// The sha512 of the file.
    pub integrity: String,
}

/// A package shipped inside another package's tarball, as npm's lockfile
/// records it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BundledPackage {
    /// Where it sits below the bundling package's `node_modules/`:
    /// `form-data`, or `form-data/node_modules/async` for one nested in
    /// another.
    pub path: String,
    /// npm's entry for it, read from the `package.json` it ships with,
    /// minus the flags npm derives from the tree (`dev`, `optional`,
    /// `devOptional`, `peer`, `inBundle`): the writer adds those from where
    /// the bundling package lands.
    pub entry: serde_json::Map<String, serde_json::Value>,
}

/// What only the text of a `bun.lock` tells.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BunFile {
    /// The `packages` by their key (`a`, `a/b` for the copy of `b` right below `a`). A
    /// package stays where it is, and as it is, unless something about it has changed.
    pub places: BTreeMap<String, BunPlace>,
    /// The keys of `patchedDependencies` in their order.
    pub patches: Vec<String>,
}

/// One entry in the `packages` of a `bun.lock`.
#[derive(Debug, Clone, PartialEq)]
pub struct BunPlace {
    pub dep_path: String,
    /// The entry as it was read.
    pub entry: Vec<serde_json::Value>,
}

/// The entry `bun.lock` has for a package shipped inside another package's tarball.
#[derive(Debug, Clone, PartialEq)]
pub struct BunBundled {
    /// Its name below the package that ships it, after the names of those it is
    /// nested in.
    pub path: Vec<String>,
    /// `name@version`, as [`LockedPackage::spec_key`] spells it.
    pub package: String,
    /// The entry as Bun wrote it.
    pub entry: serde_json::Value,
}

impl LockedPackage {
    /// A link to the folder that this package is a copy of, for a dependency called `name`.
    pub fn linked_as(&self, name: &str) -> LockedPackage {
        let dir = self.local_source.as_ref().map(LocalSource::path_posix);
        let local = LocalSource::Link(dir.unwrap_or_default().into());
        LockedPackage {
            name: name.to_string(),
            version: self.version.clone(),
            dep_path: local.dep_path(name),
            local_source: Some(local),
            ..Default::default()
        }
    }

    /// The entry of a package from `source` for which a lockfile records no version.
    pub fn without_version(name: &str, source: LocalSource) -> Self {
        Self {
            name: name.to_string(),
            version: "0.0.0".to_string(),
            version_unrecorded: true,
            dep_path: source.dep_path(name),
            local_source: Some(source),
            ..Default::default()
        }
    }

    /// The package name to use for registry / store operations — the real
    /// name behind an npm-alias when aliased, otherwise just `name`. Used
    /// at every site that derives a tarball URL, a packument URL, or an
    /// aube-store cache key so aliased entries hit the actual package
    /// instead of the alias-qualified name.
    pub fn registry_name(&self) -> &str {
        self.alias_of.as_deref().unwrap_or(&self.name)
    }

    /// Whether this package has its edge to `name` only for the peer it declares. npm,
    /// Bun and Yarn 1 list no such edge among its dependencies. A name can be both
    /// (vitest's `vite`), which only the declared ranges tell, so without them the
    /// edge counts as a dependency's.
    pub fn is_peer_edge(&self, name: &str) -> bool {
        self.declared_dependencies_known
            && self.peer_dependencies.contains_key(name)
            && !self.declared_dependencies.contains_key(name)
    }

    /// The section of the package's manifest that has its edge to `name`.
    pub fn section_of(&self, name: &str) -> Section {
        if self.peer_dependencies.contains_key(name) && !self.is_own_dependency(name) {
            Section::Peer
        } else if self.optional_dependencies.contains_key(name) {
            Section::Optional
        } else {
            Section::Prod
        }
    }

    /// Whether the package itself depends on `name`, for an edge that may be there for
    /// one of its peers. A pnpm lockfile records no declarations, but it has an optional
    /// peer among the optional dependencies. It tells nothing about a required one,
    /// which then counts as the peer.
    pub fn is_own_dependency(&self, name: &str) -> bool {
        if !self.dependencies.contains_key(name) {
            return false;
        }
        if !self.peer_dependencies.contains_key(name)
            || self.declared_dependencies.contains_key(name)
        {
            return true;
        }
        let meta = self.peer_dependencies_meta.get(name);
        !self.declared_dependencies_known
            && meta.is_some_and(|meta| meta.optional)
            && !self.optional_dependencies.contains_key(name)
    }

    /// The range that asks for this very package under [`Self::name`]. An alias names its
    /// package, since a tool would look the version up under the alias. A repository says
    /// it is one: yarn v1 takes an address without `.git` for an archive, and npm a
    /// `file:` one for a folder and an `ssh:` one for nothing it knows.
    pub fn exact_range(&self) -> String {
        match (&self.local_source, &self.alias_of) {
            (Some(source @ LocalSource::Git(git)), _) if !git.url.starts_with("git") => {
                format!("git+{}", source.specifier())
            }
            (Some(source), _) => source.specifier(),
            (None, Some(real)) => format!("npm:{real}@{}", self.version),
            (None, None) => self.version.clone(),
        }
    }

    /// The package's own version, or `None` when `version` stands in for one
    /// the lockfile doesn't record.
    pub fn recorded_version(&self) -> Option<&str> {
        (!self.version_unrecorded).then_some(self.version.as_str())
    }

    /// What a listing of `importer`'s dependencies prints as the version: the
    /// recorded one, else where the package comes from (`link:../react`), as pnpm
    /// prints it, without its credentials. A stand-in that is no version, like Bun's,
    /// says that itself.
    pub fn version_label(&self, importer: &str) -> Cow<'_, str> {
        match &self.local_source {
            Some(source)
                if self.version_unrecorded
                    && node_semver::Version::parse(&self.version).is_ok() =>
            {
                Cow::Owned(match source {
                    LocalSource::Link(_) => {
                        let target = link_from_importer(importer, &source.pnpm_path());
                        format!("link:{target}")
                    }
                    _ => aube_util::url::without_credentials(&source.pnpm_specifier()),
                })
            }
            _ => Cow::Borrowed(&self.version),
        }
    }

    /// Whether `version` is the address that `bun.lock` has for a GitHub package.
    pub fn has_bun_github_address(&self) -> bool {
        self.version.starts_with("github:")
    }

    /// The hash of the archive that Bun installs a GitHub package from
    /// ([`HostedGit::bun_archive_url`]). `bun.lock` has it beside the first digits of the
    /// commit, and so does a lockfile that was made from it. Beside a whole commit, any
    /// other lockfile has the hash of something else.
    pub fn bun_archive_integrity(&self) -> Option<&str> {
        let cut_short =
            matches!(&self.local_source, Some(LocalSource::Git(git)) if git.is_cut_short());
        let from_bun = self.has_bun_github_address() || cut_short;
        self.integrity.as_deref().filter(|_| from_bun)
    }

    /// Give a git package its whole `commit` where the lockfile has the first digits. The
    /// hash that a converted lockfile has beside them isn't of the archive of a whole one.
    pub fn complete_commit(&mut self, commit: &str) {
        let in_bun_lock = self.has_bun_github_address();
        let Some(LocalSource::Git(git)) = &mut self.local_source else {
            return;
        };
        if git.is_cut_short() && !in_bun_lock {
            git.integrity = None;
            self.integrity = None;
        }
        git.resolved = commit.to_string();
    }

    /// Canonical `"name@version"` key used as a handle in patches,
    /// approve-builds prompts, lockfile canonical maps, and display
    /// paths. Not the dep-path — that includes peer-context suffixes.
    pub fn spec_key(&self) -> String {
        format!("{}@{}", self.name, self.spec_version())
    }

    /// [`Self::version`] as [`Self::spec_key`] has it, which says what an alias stands for
    /// where another package has its name and version.
    pub(crate) fn spec_version(&self) -> Cow<'_, str> {
        match self.is_told_apart() {
            true => aliased_version(self.registry_name(), &self.version).into(),
            false => self.version.as_str().into(),
        }
    }

    /// This package's entry in a map that [`patch_groups::resolve_patched_by_version`] made,
    /// with its key. That one settles which patch an alias gets.
    pub fn lookup_patch<'a, V>(&self, map: &'a BTreeMap<String, V>) -> Option<(String, &'a V)> {
        let spec_key = self.spec_key();
        map.get(&spec_key).map(|value| (spec_key, value))
    }

    /// Exact approval key for non-registry package sources, and in a pnpm 12
    /// project for a package from one of its `namedRegistries`.
    ///
    /// Name-wide build approvals are only trustworthy for packages
    /// fetched from the configured registry. The others need to be
    /// approved by their source identity as pnpm records it in
    /// lockfile keys / `allowBuilds` placeholders.
    pub fn source_approval_key(&self) -> Option<String> {
        match &self.local_source {
            Some(source) => Some(source.source_approval_key(self.registry_name())),
            None => (self.named_registry().is_some()
                && aube_util::engine_context().approves_builds_by_registry())
            .then(|| self.registry_key()),
        }
    }

    /// What an install calls this package's build where it reports or records one.
    pub fn build_key(&self) -> String {
        self.source_approval_key()
            .unwrap_or_else(|| self.spec_key())
    }

    /// The names a build rule can give this package. One from outside the
    /// registry goes by its own name and by the one the project installs it as.
    /// An `npm:` alias goes by the registry's name alone, or it could borrow
    /// another package's approval.
    pub fn build_rule_names(&self) -> impl Iterator<Item = &str> {
        let installed_as =
            (self.local_source.is_some() && self.alias_of.is_some()).then_some(self.name.as_str());
        std::iter::once(self.registry_name()).chain(installed_as)
    }

    /// Declared peer ranges with pnpm's meta-only peers folded in as `*`.
    ///
    /// pnpm records a `peerDependencies: { x: '*' }` entry for every
    /// `peerDependenciesMeta` key a package ships without an explicit
    /// range (debug's optional `supports-color`, typescript-eslint's
    /// optional `typescript`, …). This returns `peer_dependencies` with
    /// those meta-only keys added as `*` — both what the pnpm writer emits
    /// in `packages:` and the "declared peers" set the transitive-peer
    /// pass subtracts resolved deps from. Centralizing the rule keeps the
    /// writer and the resolver's transitive-peer pass from drifting.
    pub fn peer_dependencies_with_meta_defaults(&self) -> BTreeMap<String, String> {
        let mut deps = self.peer_dependencies.clone();
        for name in self.peer_dependencies_meta.keys() {
            deps.entry(name.clone()).or_insert_with(|| "*".to_string());
        }
        deps
    }

    /// `peerDependencies` as the package's manifest declares them: the
    /// record a resolve kept ([`Self::manifest_peers`]), else the section
    /// less the `*` listed for each of [`Self::meta_only_peers`].
    pub fn manifest_peer_dependencies(&self) -> impl Iterator<Item = (&String, &String)> {
        let (peers, meta_only) = match self.manifest_peers.as_deref() {
            Some(manifest) => (&manifest.peer_dependencies, None),
            None => (&self.peer_dependencies, Some(&self.meta_only_peers)),
        };
        peers
            .iter()
            .filter(move |(peer, _)| meta_only.is_none_or(|names| !names.contains(*peer)))
    }

    /// [`Self::manifest_peer_dependencies`] with a `*` for each peer named only
    /// in [`Self::manifest_peer_dependencies_meta`].
    pub fn manifest_peer_dependencies_with_meta_defaults(&self) -> BTreeMap<String, String> {
        let mut peers: BTreeMap<String, String> = self
            .manifest_peer_dependencies()
            .map(|(name, range)| (name.clone(), range.clone()))
            .collect();
        for name in self.manifest_peer_dependencies_meta().keys() {
            peers.entry(name.clone()).or_insert_with(|| "*".to_string());
        }
        peers
    }

    /// Why the package is deprecated. pnpm's lockfile and npm's have it in different fields
    /// here, and a resolve fills both.
    pub fn deprecation(&self) -> Option<&str> {
        let recorded = self.extra_meta.get("deprecated");
        let recorded = recorded.and_then(|reason| reason.as_str());
        recorded.or(self.deprecated.as_deref())
    }

    /// Whether the package's manifest declares `name` a dependency, of any
    /// kind but peer. Without declared ranges (a pnpm lockfile records pins)
    /// every edge counts.
    pub fn declares_dependency(&self, name: &str) -> bool {
        !self.declared_dependencies_known || self.declared_dependencies.contains_key(name)
    }

    /// Whether the manifest lists `name` as bundled, whether the tarball has it or not
    /// ([`Self::ships`]). npm never installs anything for such a dependency: it finds
    /// what the tarball has, or else what is installed for others.
    pub fn lists_as_bundled(&self, name: &str) -> bool {
        self.bundled_dependencies.iter().any(|it| it == name)
    }

    /// The listed names of which the tarball has a copy, so nothing else is installed for
    /// them. npm marks the copies in its lockfile, since a tarball can lack one. pnpm's has
    /// the names alone, and each counts.
    ///
    /// `bun.lock` has no list, and Bun marks every listed name there, whether the tarball
    /// has it or not. So nothing is known of one, and [`Self::ships`] says what is marked.
    pub fn shipped(&self) -> impl Iterator<Item = &String> {
        let marked = self.bundled_packages.as_ref();
        let listed = self.bundled_dependencies.iter();
        listed.filter(move |name| marked.is_none_or(|it| it.iter().any(|it| it.path == **name)))
    }

    /// Whether the lockfile has `name` as a copy in this package's tarball
    /// ([`Self::shipped`], or Bun's mark). The copy stays as it was published, so no
    /// override of the project says anything about it.
    pub fn ships(&self, name: &str) -> bool {
        self.shipped().any(|it| it == name) || self.bun_bundles(name)
    }

    /// The [`Self::bundled_packages`] that are known.
    pub fn bundled(&self) -> &[BundledPackage] {
        self.bundled_packages.as_deref().unwrap_or_default()
    }

    /// Whether `bun.lock` has an entry for a copy of `name` right in this package's
    /// tarball.
    pub(crate) fn bun_bundles(&self, name: &str) -> bool {
        let mut bundled = self.bun_bundled.iter();
        bundled.any(|it| it.path.len() == 1 && it.path[0] == name)
    }

    /// Whether a package manager that reads the manifest links `name` from
    /// this package: a dependency it declares, or a peer it names. The
    /// resolver links others it never sees: a peer a repair added
    /// (`debug@2.6.9`'s `supports-color`), and pnpm's `*` for a peer named only
    /// in `peerDependenciesMeta`.
    pub fn manifest_links(&self, name: &str) -> bool {
        self.declares_dependency(name) || self.declares_peer(name)
    }

    /// The required peers only a repair names (`reactcss`'s `react`): a
    /// resolve auto-installs each, and a package manager that reads the
    /// manifest neither installs it nor records an edge to it. So an install
    /// from a lockfile binds each to the copy the lockfile records, a resolve
    /// that reuses the entry installs it, and npm's writer places it.
    pub fn repaired_peers(&self) -> impl Iterator<Item = (&String, &String)> {
        self.peer_dependencies.iter().filter(|(name, _)| {
            !self.manifest_links(name)
                && !self.meta_only_peers.contains(*name)
                && !self
                    .peer_dependencies_meta
                    .get(*name)
                    .is_some_and(|meta| meta.optional)
        })
    }

    /// Whether `bun.lock` gets a place for what the edge `name` leads to: what the package's
    /// entry can list, less what the tarball ships. That is what its manifest names, a peer
    /// that only `peerDependenciesMeta` has included, and [`Self::repaired_peers`]. A graph
    /// from pnpm's or Yarn's lockfile also has the dependencies that the compatibility
    /// database adds there (`got@9`'s `@types/keyv`), which no manifest names.
    pub(crate) fn has_place_in_bun_lock(&self, name: &str) -> bool {
        !self.ships(name)
            && (self.manifest_links(name)
                || self.manifest_peer_dependencies_meta().contains_key(name)
                || self.repaired_peers().any(|(peer, _)| peer == name))
    }

    /// Whether the package's manifest declares `name` a peer.
    pub fn declares_peer(&self, name: &str) -> bool {
        match self.manifest_peers.as_deref() {
            Some(manifest) => manifest.peer_dependencies.contains_key(name),
            None => {
                self.peer_dependencies.contains_key(name) && !self.meta_only_peers.contains(name)
            }
        }
    }

    /// `peerDependenciesMeta` as the package's manifest declares it.
    pub fn manifest_peer_dependencies_meta(&self) -> &BTreeMap<String, PeerDepMeta> {
        self.manifest_peers
            .as_deref()
            .map_or(&self.peer_dependencies_meta, |manifest| {
                &manifest.peer_dependencies_meta
            })
    }
}

/// [`LockedPackage::manifest_peers`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestPeers {
    pub peer_dependencies: BTreeMap<String, String>,
    pub peer_dependencies_meta: BTreeMap<String, PeerDepMeta>,
}

impl ManifestPeers {
    /// The record to keep for a package whose resolved peer sections are
    /// `peers` and `meta`: `None` when the manifest's are the same.
    pub fn unless_same(
        self,
        peers: &BTreeMap<String, String>,
        meta: &BTreeMap<String, PeerDepMeta>,
    ) -> Option<Box<Self>> {
        (self.peer_dependencies != *peers || self.peer_dependencies_meta != *meta)
            .then(|| Box::new(self))
    }
}

#[cfg(test)]
mod locked_package_tests {
    use super::*;
    use std::path::PathBuf;

    fn pkg() -> LockedPackage {
        LockedPackage {
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            integrity: Some("sha512-abc".to_string()),
            dependencies: BTreeMap::new(),
            optional_dependencies: BTreeMap::new(),
            peer_dependencies: BTreeMap::new(),
            peer_dependencies_meta: BTreeMap::new(),
            meta_only_peers: BTreeSet::new(),
            manifest_peers: None,
            dep_path: "pkg@1.0.0".to_string(),
            local_source: None,
            os: PlatformList::default(),
            cpu: PlatformList::default(),
            libc: PlatformList::default(),
            bundled_dependencies: Vec::new(),
            bundled_dependencies_declared: BundledDeclaration::Names,
            tarball_url: None,
            registry_git_hosted: false,
            force_tarball_url: false,
            alias_of: None,
            yarn_checksum: None,
            yarn_archive_url: None,
            bun_git_tag: None,
            bun_bundled: Vec::new(),
            version_unrecorded: false,
            engines: Default::default(),
            bin: BTreeMap::new(),
            declared_dependencies: BTreeMap::new(),
            declared_dependencies_known: false,
            declared_optional: BTreeSet::new(),
            unfetched_optional: BTreeSet::new(),
            license: Default::default(),
            npm_only: Default::default(),
            funding: Default::default(),
            optional: false,
            transitive_peer_dependencies: Vec::new(),
            extra_meta: BTreeMap::new(),
            has_install_script: false,
            has_prepare_script: false,
            has_shrinkwrap: false,
            in_bundle: false,
            bundled_packages: None,
            deprecated: None,
            applied_extension: None,
            npm_patch: None,
        }
    }

    #[test]
    fn a_dependency_has_the_section_that_its_package_has_it_in() {
        let names = |names: &[&str]| -> BTreeMap<String, String> {
            let names = names.iter().map(|name| (name.to_string(), "1.0.0".into()));
            names.collect()
        };
        let optional = PeerDepMeta { optional: true };
        let mut package = LockedPackage {
            dependencies: names(&["plain", "maybe", "peer", "either"]),
            optional_dependencies: names(&["maybe"]),
            peer_dependencies: names(&["peer", "either"]),
            peer_dependencies_meta: BTreeMap::from([("either".to_string(), optional)]),
            ..Default::default()
        };
        // An optional peer that the package has among its dependencies is one of them.
        let expected = [
            ("plain", Section::Prod),
            ("maybe", Section::Optional),
            ("peer", Section::Peer),
            ("either", Section::Prod),
        ];
        for (name, section) in expected {
            assert_eq!(package.section_of(name), section, "{name}");
        }
        package.declared_dependencies_known = true;
        assert_eq!(package.section_of("either"), Section::Peer);
        package.declared_dependencies = names(&["either"]);
        assert_eq!(package.section_of("either"), Section::Prod);
    }

    #[test]
    fn source_approval_key_ignores_registry_git_hosted_packages() {
        let mut pkg = pkg();
        pkg.registry_git_hosted = true;

        assert_eq!(pkg.source_approval_key(), None);
    }

    #[test]
    fn lookup_patch_matches_plain_spec_key() {
        let pkg = pkg();
        let map = BTreeMap::from([("pkg@1.0.0".to_string(), "patch".to_string())]);
        assert_eq!(
            pkg.lookup_patch(&map),
            Some(("pkg@1.0.0".to_string(), &"patch".to_string()))
        );
    }

    #[test]
    fn lookup_patch_takes_an_alias_by_its_folder() {
        let mut pkg = pkg();
        pkg.name = "odd-alias".to_string();
        pkg.version = "3.0.1".to_string();
        pkg.alias_of = Some("is-odd".to_string());

        let mut map = BTreeMap::from([("is-odd@3.0.1".to_string(), "registry-patch")]);
        assert_eq!(pkg.lookup_patch(&map), None);
        map.insert("odd-alias@3.0.1".to_string(), "alias-patch");
        assert_eq!(
            pkg.lookup_patch(&map),
            Some(("odd-alias@3.0.1".to_string(), &"alias-patch"))
        );
    }

    #[test]
    fn lookup_patch_returns_none_when_unpatched() {
        let pkg = pkg();
        let map = BTreeMap::from([("other@2.0.0".to_string(), "patch".to_string())]);
        assert_eq!(pkg.lookup_patch(&map), None);
    }

    #[test]
    fn source_approval_key_uses_source_spec_for_local_sources() {
        let mut pkg = pkg();
        pkg.dep_path = "pkg@file+abc(peer@1.0.0)".to_string();
        pkg.local_source = Some(LocalSource::Directory(PathBuf::from("vendor/pkg")));

        assert_eq!(
            pkg.source_approval_key(),
            Some("pkg@file:vendor/pkg".to_string())
        );
    }

    #[test]
    fn source_approval_key_normalizes_a_local_path() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::Directory(PathBuf::from("./vendor/pkg")));
        assert_eq!(
            pkg.source_approval_key(),
            Some("pkg@file:vendor/pkg".to_string())
        );
        assert_eq!(
            pkg.source_approval_key().as_deref(),
            Some("pkg@file:vendor/pkg")
        );
    }

    #[test]
    fn source_approval_key_uses_raw_remote_tarball_url() {
        let mut pkg = pkg();
        pkg.dep_path = "pkg@url+abc123".to_string();
        pkg.local_source = Some(LocalSource::RemoteTarball(RemoteTarballSource {
            url: "https://example.com/pkg.tgz".to_string(),
            integrity: "sha512-tarball".to_string(),
            git_hosted: false,
        }));

        assert_eq!(
            pkg.source_approval_key(),
            Some("pkg@https://example.com/pkg.tgz".to_string())
        );
    }

    #[test]
    fn a_git_source_is_written_as_pnpm_writes_it() {
        let commit = "0123456789012345678901234567890123456789";
        for (url, subpath, written) in [
            (
                "https://h.example/o/r.git",
                None,
                "git+https://h.example/o/r.git#",
            ),
            (
                "ssh://git@h.example/o/r.git",
                None,
                "git+ssh://git@h.example/o/r.git#",
            ),
            (
                "git+ssh://git@h.example/o/r.git",
                None,
                "git+ssh://git@h.example/o/r.git#",
            ),
            (
                "git@h.example:o/r.git",
                None,
                "git+ssh://git@h.example/o/r.git#",
            ),
            ("file:///srv/r.git", None, "git+file:///srv/r.git#"),
            (
                "https://h.example/o/r.git",
                Some("packages/sub"),
                "git+https://h.example/o/r.git#",
            ),
        ] {
            let source = LocalSource::Git(GitSource {
                url: url.to_string(),
                committish: None,
                resolved: commit.to_string(),
                integrity: None,
                subpath: subpath.map(str::to_string),
            });
            let path = subpath.map_or(String::new(), |path| format!("&path:/{path}"));
            assert_eq!(source.pnpm_specifier(), format!("{written}{commit}{path}"));
            assert_eq!(
                source.git_repository_approval_key("dep"),
                Some(format!("dep@{}", written.trim_end_matches('#')))
            );
        }
    }

    /// The folder's manifest has its version. What a reader or Yarn puts in its
    /// place must not pass for it.
    #[test]
    fn no_format_records_a_version_for_a_linked_folder() {
        for (file, text) in [
            (
                "pnpm-lock.yaml",
                "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      linked:\n        \
                 specifier: link:./linked\n        version: link:linked\n",
            ),
            (
                "package-lock.json",
                r#"{ "name": "root", "lockfileVersion": 3, "packages": {
                    "": { "dependencies": { "linked": "file:linked" } },
                    "linked": {},
                    "node_modules/linked": { "resolved": "linked", "link": true }
                } }"#,
            ),
            (
                "yarn.lock",
                "# yarn lockfile v1\n\n\n\"linked@link:./linked\":\n  version \"0.0.0\"\n  uid \"\"\n",
            ),
            (
                "yarn.lock",
                "__metadata:\n  version: 8\n  cacheKey: 10\n\n\"linked@portal:./linked\":\n  \
                 version: 0.0.0-use.local\n  resolution: \"linked@portal:./linked\"\n  \
                 languageName: node\n  linkType: soft\n",
            ),
            (
                "bun.lock",
                r#"{ "lockfileVersion": 1,
                    "workspaces": { "": { "name": "root", "dependencies": { "linked": "link:linked" } } },
                    "packages": { "linked": ["linked@link:linked", {}] } }"#,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(file), text).unwrap();
            let graph = parse_lockfile(dir.path(), &aube_manifest::PackageJson::default())
                .unwrap_or_else(|e| panic!("{text}\n{e}"));
            let linked = graph.packages.values().find(|pkg| pkg.name == "linked");
            let linked = linked.unwrap_or_else(|| panic!("no package in {text}"));
            assert_eq!(linked.recorded_version(), None, "{text}");
            let listed = linked.version_label(".");
            assert!(!listed.starts_with("0.0.0"), "listed as {listed}: {text}");
        }
    }

    /// A version is printed and saved. Where the lockfile has an address in place of
    /// one, it is read without the credentials, and written back with them.
    #[test]
    fn an_address_in_place_of_a_version_has_no_credentials() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let git = format!("git+https://ci:secret@github.com/acme/dep#{commit}");
        let tarball = "https://ci:secret@h.example/dep.tgz?X-Amz-Signature=secret";
        let bun = |address: &str, tag: &str| {
            format!(
                r#"{{ "lockfileVersion": 1, "workspaces": {{ "": {{ "dependencies": {{ "dep": "{address}" }} }} }},
                    "packages": {{ "dep": ["dep@{address}", {{}}{tag}] }} }}"#
            )
        };
        // pnpm's reader gives a direct archive a placeholder, and one below another
        // package its address.
        let pnpm = format!(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      parent:\n        \
             specifier: 1.0.0\n        version: 1.0.0\n\npackages:\n\n  dep@{tarball}:\n    \
             resolution: {{integrity: sha512-dep, tarball: {tarball}}}\n\n  parent@1.0.0:\n    \
             resolution: {{integrity: sha512-parent}}\n\nsnapshots:\n\n  dep@{tarball}: {{}}\n\n  \
             parent@1.0.0:\n    dependencies:\n      dep: {tarball}\n"
        );
        let read_as = "https://h.example/dep.tgz?X-Amz-Signature=***".to_string();
        for (kind, text, address, version) in [
            (
                LockfileKind::Bun,
                bun(&git, &format!(r#", "{commit}""#)),
                git.as_str(),
                format!("git+https://github.com/acme/dep#{commit}"),
            ),
            (
                LockfileKind::Bun,
                bun(tarball, ""),
                tarball,
                read_as.clone(),
            ),
            (LockfileKind::Pnpm, pnpm, tarball, read_as),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(kind.filename());
            std::fs::write(&file, &text).unwrap();
            let dependencies = match kind {
                LockfileKind::Pnpm => serde_json::json!({ "parent": "1.0.0" }),
                _ => serde_json::json!({ "dep": address }),
            };
            let manifest: aube_manifest::PackageJson =
                serde_json::from_value(serde_json::json!({ "dependencies": dependencies }))
                    .unwrap();
            let graph = parse_lockfile(dir.path(), &manifest).unwrap();
            let dep = graph.packages.values().find(|pkg| pkg.name == "dep");
            let dep = dep.unwrap_or_else(|| panic!("no package in {text}"));
            assert_eq!(dep.version, version, "{text}");
            assert_eq!(dep.version_label("."), version, "{text}");

            rewrite_lockfile_as(dir.path(), &graph, &manifest, kind).unwrap();
            let written = std::fs::read_to_string(&file).unwrap();
            let key = format!("dep@{address}");
            assert!(written.contains(&key), "expected {key} in:\n{written}");
        }
    }

    #[test]
    fn a_listing_shows_a_recorded_version_or_the_source() {
        let git = LocalSource::Git(GitSource {
            url: "https://ci:secret@h.example/acme/dep".to_string(),
            committish: None,
            resolved: "0123456".to_string(),
            integrity: None,
            subpath: None,
        });
        let mut dep = LockedPackage::without_version("dep", git);
        assert_eq!(
            dep.version_label("."),
            "git+https://h.example/acme/dep#0123456"
        );
        dep.version = "github:acme/dep#0123456".to_string();
        assert_eq!(dep.version_label("."), "github:acme/dep#0123456");
        dep.version = "0.0.0".to_string();
        dep.version_unrecorded = false;
        assert_eq!(dep.version_label("."), "0.0.0");

        let tarball = LocalSource::RemoteTarball(RemoteTarballSource {
            url: "https://h.example/dep.tgz?token=secret&v=1".to_string(),
            integrity: String::new(),
            git_hosted: false,
        });
        for (source, listed) in [
            (tarball, "https://h.example/dep.tgz?token=***&v=1"),
            (LocalSource::Link("dep".into()), "link:../../dep"),
            (LocalSource::Link("/opt/dep".into()), "link:/opt/dep"),
        ] {
            let dep = LockedPackage::without_version("dep", source);
            assert_eq!(dep.version_label("packages/app"), listed);
        }
    }

    /// The hash beside the first digits of a commit is of Bun's archive, in any lockfile.
    #[test]
    fn a_completed_commit_drops_the_hash_of_buns_archive() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let hash = Some("sha512-bun".to_string());
        for (version, locked, of_bun, kept) in [
            ("1.0.0", &commit[..7], true, false),
            ("github:acme/pkg#0123456", &commit[..7], true, true),
            ("1.0.0", commit, false, true),
        ] {
            let mut pkg = pkg();
            pkg.version = version.to_string();
            pkg.integrity = hash.clone();
            pkg.local_source = Some(LocalSource::Git(GitSource {
                url: "https://github.com/acme/pkg.git".to_string(),
                committish: None,
                resolved: locked.to_string(),
                integrity: hash.clone(),
                subpath: None,
            }));
            let case = format!("{version} at {locked}");
            assert_eq!(pkg.bun_archive_integrity().is_some(), of_bun, "{case}");

            pkg.complete_commit(commit);
            let Some(LocalSource::Git(git)) = &pkg.local_source else {
                panic!("{case}: {:?}", pkg.local_source);
            };
            assert_eq!(git.resolved, commit, "{case}");
            assert_eq!(git.integrity.is_some(), kept, "{case}");
            assert_eq!(pkg.integrity.is_some(), kept, "{case}");
        }
    }

    #[test]
    fn git_repository_approval_key_omits_resolved_commit() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::Git(GitSource {
            url: "https://github.com/acme/pkg.git".to_string(),
            committish: Some("main".to_string()),
            resolved: "0123456789012345678901234567890123456789".to_string(),
            integrity: None,
            subpath: None,
        }));

        assert_eq!(
            pkg.local_source.unwrap().git_repository_approval_key("pkg"),
            Some("pkg@git+https://github.com/acme/pkg.git".to_string())
        );
    }

    #[test]
    fn hosted_git_archive_keys_as_its_repository() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::RemoteTarball(RemoteTarballSource {
            url: "https://codeload.github.com/acme/pkg/tar.gz/0123456789012345678901234567890123456789"
                .to_string(),
            integrity: String::new(),
            git_hosted: true,
        }));
        assert_eq!(
            pkg.local_source.unwrap().git_repository_approval_key("pkg"),
            Some("pkg@git+https://github.com/acme/pkg.git".to_string())
        );

        pkg.local_source = Some(LocalSource::RemoteTarball(RemoteTarballSource {
            url: "https://example.com/pkg-1.0.0.tgz".to_string(),
            integrity: String::new(),
            git_hosted: false,
        }));
        assert_eq!(
            pkg.local_source.unwrap().git_repository_approval_key("pkg"),
            None
        );
    }

    #[test]
    fn a_git_source_has_one_identity_and_nothing_else_has_one() {
        const COMMIT: &str = "0123456789012345678901234567890123456789";
        for (source, identity) in [
            (
                "git+https://h.example/o/r.git",
                "git+https://h.example/o/r.git",
            ),
            (
                "https://me:token@h.example/o/r.git",
                "git+https://h.example/o/r.git",
            ),
            ("ssh://git@H.Example/O/r", "git+ssh://git@h.example/O/r"),
            (
                "ssh://git@h.example:o/r.git",
                "git+ssh://git@h.example/o/r.git",
            ),
            ("git@h.example:o/r.git", "git+ssh://git@h.example/o/r.git"),
            ("git@H.example:@O/r", "git+ssh://git@h.example/@O/r"),
            (
                "git@h.example:/srv/r.git",
                "git+ssh://git@h.example/srv/r.git",
            ),
            (
                "ssh://git@h.example/srv/r.git",
                "git+ssh://git@h.example/srv/r.git",
            ),
            (
                "ssh://git@[2001:DB8::1]:2222/O/r",
                "git+ssh://git@[2001:db8::1]:2222/O/r",
            ),
            (
                "ssh://git@h.example:2222/o/r",
                "git+ssh://git@h.example:2222/o/r",
            ),
            ("git://h.example/o/r.git", "git+git://h.example/o/r.git"),
            ("file:///srv/r.git", "git+file:///srv/r.git"),
            ("o/r", "git+https://github.com/o/r"),
            ("github:O/r", "git+https://github.com/o/r"),
            ("gitlab:o/r", "git+https://gitlab.com/o/r"),
            ("bitbucket:o/r", "git+https://bitbucket.org/o/r"),
            ("git@gitlab.com:a/b/r.git", "git+https://gitlab.com/a/b/r"),
            ("git@GitHub.com:O/r", "git+https://github.com/o/r"),
            ("git+ssh://git@GitHub.com:o/r", "git+https://github.com/o/r"),
            (
                "https://me:Token@GitHub.com/o/r",
                "git+https://github.com/o/r",
            ),
        ] {
            for (pin, pinned) in [
                (String::new(), String::new()),
                ("#path:a/b".into(), "#path:/a/b".into()),
                (format!("#{COMMIT}"), format!("#{COMMIT}")),
                (
                    format!("#{COMMIT}&path:/a/b"),
                    format!("#{COMMIT}&path:/a/b"),
                ),
                (
                    format!("#{COMMIT}&path:a/b"),
                    format!("#{COMMIT}&path:/a/b"),
                ),
            ] {
                let repository = match identity.strip_suffix(".git") {
                    Some(bare) if pin.contains(COMMIT) => bare,
                    _ => identity,
                };
                let identity = Some(format!("{repository}{pinned}"));
                let spelled = format!("{source}{pin}");
                assert_eq!(git_source_identity(&spelled), identity, "{spelled}");
                let again = identity.as_deref().and_then(git_source_identity);
                assert_eq!(again, identity, "{spelled}");
            }
        }
        for other in [
            "file:dep",
            "file:../@scope/dep",
            "file:../a@b:c",
            "link:../@scope/dep",
            "portal:packages/dep",
            "exec:gen.js",
            "workspace:packages/dep",
            "https://h.example/dep.tgz",
            "https://h.example/o/r",
            "https://github.com/o/r/archive/refs/tags/v1.tar.gz",
            "url+0123456789abcdef",
            "1.0.0",
        ] {
            assert_eq!(git_source_identity(other), None, "{other}");
        }
    }

    #[test]
    fn approval_keys_hold_no_login() {
        let git = |login: &str| {
            LocalSource::Git(GitSource {
                url: format!("https://{login}github.com/acme/pkg.git"),
                committish: None,
                resolved: "0123456789012345678901234567890123456789".to_string(),
                integrity: None,
                subpath: None,
            })
        };
        let keys = |source: LocalSource| {
            let mut pkg = pkg();
            pkg.local_source = Some(source);
            (
                pkg.source_approval_key(),
                pkg.local_source.unwrap().git_repository_approval_key("pkg"),
            )
        };
        assert_eq!(keys(git("me:token@")), keys(git("")));
    }

    #[test]
    fn git_repository_approval_key_normalizes_an_existing_git_prefix() {
        let mut pkg = pkg();
        pkg.local_source = Some(LocalSource::Git(GitSource {
            url: "git+ssh://git@github.com/acme/pkg.git".to_string(),
            committish: None,
            resolved: "0123456789012345678901234567890123456789".to_string(),
            integrity: None,
            subpath: None,
        }));

        assert_eq!(
            pkg.local_source.unwrap().git_repository_approval_key("pkg"),
            Some("pkg@git+ssh://git@github.com/acme/pkg.git".to_string())
        );
    }
}

/// Metadata about a single declared peer dependency. Matches the shape of
/// `peerDependenciesMeta` in package.json.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerDepMeta {
    /// When true, an unmet peer is silently allowed rather than warned about.
    pub optional: bool,
}

impl LockfileGraph {
    /// Get all direct dependencies of the root project.
    pub fn root_deps(&self) -> &[DirectDep] {
        self.importers.get(".").map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// Get a package by its dep_path key.
    pub fn get_package(&self, dep_path: &str) -> Option<&LockedPackage> {
        self.packages.get(dep_path)
    }

    /// Whether `dep` is npm's link at the root to a project that the root doesn't depend on.
    /// npm links every project there, and the row of such a one has no specifier.
    pub fn links_undeclared_project(&self, dep: &DirectDep) -> bool {
        dep.specifier.is_none() && !self.npm_tree.is_empty()
    }

    /// Whether the graph has the package a lockfile keeps under `locked`, or one of the
    /// entries it was split into ([`locked_key`]).
    pub fn holds(&self, locked: &str) -> bool {
        let from = (Bound::Included(locked), Bound::Unbounded);
        let next = self.packages.range::<str, _>(from).next();
        next.is_some_and(|(key, _)| locked_key(key) == locked)
    }

    /// The key of the package that `parent.dependencies[name] == value` leads
    /// to, or `None` when it leads out of the graph. A key joined by hand misses
    /// every git and tarball package, whose edges hold a URL: see
    /// [`resolve_dep_edge`].
    pub fn edge_target(&self, name: &str, value: &str) -> Option<String> {
        resolve_dep_edge(name, value, |key| self.packages.contains_key(key))
    }

    /// Whether `pkg` has a copy of its own for its peer `name`, in a graph whose keys name
    /// what provides each peer, as a pnpm lockfile's do. A key too long to name anything
    /// counts as naming this peer.
    pub fn satisfies_own_peer(&self, pkg: &LockedPackage, name: &str) -> bool {
        let Some(edge) = pkg.dependencies.get(name) else {
            return false;
        };
        // An alias goes by the name of its package, and a folder may by its path alone.
        let target = self.edge_target(name, edge);
        let provider = target.map_or(name, |key| self.packages[&key].registry_name());
        let source = edge.contains(['@', ':']).then(|| without_peers(edge));
        let names_it = |segment: &str| {
            let named = segment.strip_prefix(provider);
            named.is_some_and(|rest| rest.starts_with('@'))
                || source.is_some_and(|source| segment.starts_with(source))
                || !segment.contains(['@', '='])
        };
        !pkg.optional_dependencies.contains_key(name)
            && !edge.starts_with("link:")
            && !pkg.dep_path.split('(').skip(1).any(names_it)
    }

    /// BFS the transitive closure of `roots` through `self.packages`,
    /// returning every reachable dep_path (roots included). Missing
    /// roots are skipped silently — a root without a matching package
    /// is treated as a leaf, which matches what `filter_deps` /
    /// `subset_to_importer` need when a retained importer points at a
    /// package that was never fully installed (e.g. optional deps
    /// filtered out on this platform).
    ///
    /// `LockedPackage.dependencies` maps `child_name → dep_path tail`,
    /// so each child's full key reconstructs as `{child_name}@{tail}`.
    fn transitive_closure<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> std::collections::HashSet<String> {
        self.closure_along(roots, |_, _| true)
    }

    /// [`Self::transitive_closure`] along the edges `follow` accepts, given the
    /// package and the dependency's name.
    pub fn closure_along<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a str>,
        follow: impl Fn(&LockedPackage, &str) -> bool,
    ) -> std::collections::HashSet<String> {
        let mut reachable: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        for root in roots {
            if reachable.insert(root.to_string()) {
                queue.push_back(root.to_string());
            }
        }
        while let Some(dep_path) = queue.pop_front() {
            let Some(pkg) = self.packages.get(&dep_path) else {
                continue;
            };
            // Readers mirror active optional edges into `dependencies`; a graph
            // built by hand need not.
            for (child_name, child_version) in
                pkg.dependencies.iter().chain(&pkg.optional_dependencies)
            {
                if !follow(pkg, child_name) {
                    continue;
                }
                // Resolve across reader conventions (yarn full dep_path,
                // npm/pnpm tail, git/tarball URL); `None` = edge outside the
                // graph, skip. A raw `name@tail` reconstruction doubled the
                // name for yarn's full-dep_path values and under-walked the
                // closure — see `resolve_dep_edge`.
                let Some(child_key) =
                    resolve_dep_edge(child_name, child_version, |k| self.packages.contains_key(k))
                else {
                    continue;
                };
                if reachable.insert(child_key.clone()) {
                    queue.push_back(child_key);
                }
            }
        }
        reachable
    }

    /// Reverse ("ancestor") closure: the seed dep_paths UNION every package
    /// that transitively IMPORTS a seed. The mirror image of
    /// [`transitive_closure`], which walks child edges (what a package depends
    /// on); this walks importer edges (what depends on a package).
    ///
    /// Bounded to the affected subtree BY CONSTRUCTION: a package that does not
    /// transitively import a seed is never reached, so unrelated top-level
    /// subtrees are excluded no matter how large the tree — a project with one
    /// phantom-breaker plus 10k unrelated deps yields a closure of just the
    /// breaker's importer subtree. The only way this approaches the whole tree
    /// is a *foundational* seed (everything imports it); phantom breakers are
    /// empirically never foundational, so a large closure is a signal, not a norm.
    ///
    /// Why the closure and not the package alone: disk-materializing only a
    /// transitively-consumed package leaves every store-resident importer
    /// resolving the un-materialized shared-store copy — a silent singleton
    /// split (two realpaths, two module instances). Materializing the whole
    /// importer closure makes every consumer load the one project-local copy.
    ///
    /// The project root is the natural top boundary: root importers are the
    /// project itself, not a materializable package, so the walk stops at the
    /// `packages` it can reach. Missing seeds are treated as leaves (skipped),
    /// matching `transitive_closure`.
    ///
    /// Registry-only edge caveat (same as `transitive_closure`): the child key is
    /// rebuilt as the plain `{name}@{tail}`, NOT the `name@git+<hash>` /
    /// `name@url+<hash>` form a git/tarball dep carries, so an importer reached
    /// ONLY through a git/tarball intermediary is not walked. This does not weaken
    /// the disk-materialize soundness in practice: disk-materialize is
    /// registry-only, so such an intermediary could not materialize anyway — the
    /// split it would cause is a boundary of registry-only materialization, not a
    /// missed closure member.
    pub fn importer_closure<'a>(
        &self,
        seeds: impl IntoIterator<Item = &'a str>,
    ) -> std::collections::HashSet<String> {
        use std::collections::{HashMap, HashSet, VecDeque};

        // Invert every forward edge once into child_dep_path → [importer
        // dep_paths]. Keyed by the reconstructed child key (`{name}@{tail}`,
        // identical to `transitive_closure`'s reconstruction) so it lines up
        // with `packages` keys and the seed dep_paths. Importer values borrow
        // the `packages` keys (live for `&self`), so only the child keys allocate.
        let mut importers_of: HashMap<String, Vec<&str>> = HashMap::new();
        for (parent_dep_path, pkg) in &self.packages {
            for (child_name, child_tail) in &pkg.dependencies {
                // Resolve across reader conventions so a yarn full-dep_path
                // edge maps to the real child key (a raw `name@tail` doubled
                // it); `None` = edge outside the graph, skip.
                if let Some(child_key) =
                    resolve_dep_edge(child_name, child_tail, |k| self.packages.contains_key(k))
                {
                    importers_of
                        .entry(child_key)
                        .or_default()
                        .push(parent_dep_path.as_str());
                }
            }
        }

        let mut closure: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        for seed in seeds {
            if closure.insert(seed.to_string()) {
                queue.push_back(seed.to_string());
            }
        }
        while let Some(dep_path) = queue.pop_front() {
            let Some(importers) = importers_of.get(&dep_path) else {
                continue;
            };
            for importer in importers {
                if closure.insert((*importer).to_string()) {
                    queue.push_back((*importer).to_string());
                }
            }
        }
        closure
    }

    /// BFS distance from the importers' direct dependencies to every reachable
    /// package, keyed by dep_path. A direct dep is depth 0; a package absent
    /// from the result is unreachable.
    ///
    /// Seeded from EVERY importer, not just the root. `root_deps` reads only
    /// `importers["."]`, so in a workspace a member's direct dependency would be
    /// unreachable here and sort as if infinitely deep — the opposite of what
    /// hidden-hoist name selection wants, since that dependency is exactly the
    /// copy the member's own code resolves.
    ///
    /// First-write-wins over a FIFO queue, so a cycle terminates (each dep_path
    /// is enqueued at most once) and the recorded depth is the shortest one.
    ///
    /// Walks `optional_dependencies` as well as `dependencies`. This struct
    /// documents active optional edges as mirrored into `dependencies`, and
    /// `yarn/berry.rs` does not uphold that — it assigns the two maps from
    /// separate sources with no merge.
    ///
    /// DEFENSIVE, not a live fix. Every route to the linker runs
    /// `platform::filter_graph` first, and its GC walk follows `dependencies`
    /// from the same seeds through the same edge predicate, then retains only
    /// what it reached. So on a berry graph an optional-only-reachable package
    /// is deleted from `packages` upstream rather than arriving here without a
    /// depth — the chain cannot add a key on any real install. It keeps this
    /// function honest for a caller that runs before that GC.
    pub fn dependency_depths(&self) -> std::collections::HashMap<&str, usize> {
        use std::collections::hash_map::Entry;
        use std::collections::{HashMap, VecDeque};

        let mut depths: HashMap<&str, usize> = HashMap::new();
        let mut queue: VecDeque<&str> = VecDeque::new();
        for deps in self.importers.values() {
            for direct in deps {
                let Some((key, _)) = self.packages.get_key_value(&direct.dep_path) else {
                    continue;
                };
                if let Entry::Vacant(slot) = depths.entry(key.as_str()) {
                    slot.insert(0);
                    queue.push_back(key.as_str());
                }
            }
        }
        while let Some(dep_path) = queue.pop_front() {
            let depth = depths[dep_path];
            let Some(pkg) = self.packages.get(dep_path) else {
                continue;
            };
            for (child_name, child_tail) in pkg
                .dependencies
                .iter()
                .chain(pkg.optional_dependencies.iter())
            {
                // Same edge reconstruction `importer_closure` uses, so a yarn
                // full-dep_path edge maps to the real child key.
                let Some(child_key) =
                    resolve_dep_edge(child_name, child_tail, |k| self.packages.contains_key(k))
                else {
                    continue;
                };
                let Some((key, _)) = self.packages.get_key_value(&child_key) else {
                    continue;
                };
                // Vacant-only, never a bare `insert`: `insert` OVERWRITES and
                // returns the old value, so `if insert(..).is_none()` guards the
                // queue push while still letting a later, deeper visit clobber
                // the recorded depth — last-write-wins, the inverse of what this
                // returns. A cycle makes it observable: a seed re-reached around
                // the loop lands at the cycle length instead of 0.
                if let Entry::Vacant(slot) = depths.entry(key.as_str()) {
                    slot.insert(depth + 1);
                    queue.push_back(key.as_str());
                }
            }
        }
        depths
    }

    /// The package each name resolves to from a hidden hoist tree, one per
    /// name, in claim order. `select` gates the names.
    ///
    /// Claim order mirrors pnpm's hoist sort ("by depth and then
    /// alphabetically"): root direct dependencies reserve their name first,
    /// then the SHALLOWEST copy of each remaining name wins, dep_path breaking
    /// a tie. Sweeping `packages` instead claims in dep_path order, which
    /// tracks nothing about the graph — `1.0.0` beats `2.0.0` while `10.0.0`
    /// beats `9.0.0`. Shallowest-wins reproduces what a hoisted npm install
    /// leaves at top level, which is the resolution a phantom-importing author
    /// relied on.
    ///
    /// Divergence from pnpm: pnpm ranks a candidate by its PARENT's depth and
    /// ties on the parent's node id; this ranks by the candidate's own depth
    /// and ties on its own dep_path. Root priority is NOT a divergence — pnpm
    /// pre-reserves the root importer's aliases the same way.
    pub fn hoist_order(&self, select: &dyn Fn(&str) -> bool) -> Vec<(&str, &LockedPackage)> {
        let mut claimed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut packages = Vec::new();
        for direct in self.root_deps() {
            let Some((dep_path, pkg)) = self.packages.get_key_value(&direct.dep_path) else {
                continue;
            };
            if pkg.local_source.is_some() || !select(&pkg.name) {
                continue;
            }
            if claimed.insert(pkg.name.as_str()) {
                packages.push((dep_path.as_str(), pkg));
            }
        }

        let depths = self.dependency_depths();
        let mut candidates: Vec<(&str, &LockedPackage)> = self
            .packages
            .iter()
            .filter(|(_, pkg)| pkg.local_source.is_none() && select(&pkg.name))
            .map(|(dep_path, pkg)| (dep_path.as_str(), pkg))
            .collect();
        // Unreachable sorts last rather than being dropped: it is still a real
        // package in the graph, and a name nothing else claims should get its
        // alias rather than none at all.
        candidates.sort_by(|(a, _), (b, _)| {
            let a_depth = depths.get(a).copied().unwrap_or(usize::MAX);
            let b_depth = depths.get(b).copied().unwrap_or(usize::MAX);
            a_depth.cmp(&b_depth).then_with(|| a.cmp(b))
        });
        for (dep_path, pkg) in candidates {
            if claimed.insert(pkg.name.as_str()) {
                packages.push((dep_path, pkg));
            }
        }
        packages
    }

    /// Link each optional peer a package declares but the graph leaves
    /// unresolved to the copy a hidden hoist tree would expose to it. pnpm
    /// resolves a peer only from the package's ancestors, and the package then
    /// reaches a copy elsewhere in the tree through the hidden hoist, which a
    /// package in a shared store can't see. `hoisted` is the names the hoist
    /// admits. Only packages already in the graph are linked, so the graph has
    /// to be filtered to the host first, or a copy reached only through another
    /// platform's package could win.
    pub fn link_unresolved_optional_peers(&mut self, hoisted: &dyn Fn(&str) -> bool) {
        let wanted: BTreeSet<&str> = self
            .packages
            .values()
            .flat_map(|pkg| {
                pkg.peer_dependencies_meta
                    .iter()
                    .filter(|(name, meta)| meta.optional && !pkg.dependencies.contains_key(*name))
                    .map(|(name, _)| name.as_str())
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        let targets: BTreeMap<String, String> = self
            .hoist_order(&|name| wanted.contains(name) && hoisted(name))
            .into_iter()
            .map(|(dep_path, pkg)| {
                let edge = dep_path
                    .strip_prefix(&format!("{}@", pkg.name))
                    .unwrap_or(dep_path);
                (pkg.name.clone(), edge.to_string())
            })
            .collect();
        for pkg in self.packages.values_mut() {
            let links: Vec<(String, String)> = pkg
                .peer_dependencies_meta
                .iter()
                .filter(|(name, meta)| {
                    meta.optional && **name != pkg.name && !pkg.dependencies.contains_key(*name)
                })
                .filter_map(|(name, _)| Some((name.clone(), targets.get(name)?.clone())))
                .collect();
            pkg.dependencies.extend(links);
        }
    }

    /// Clone only the `packages` entries whose keys are in `reachable`.
    /// Paired with `transitive_closure` to produce the pruned
    /// `LockfileGraph.packages` for `filter_deps` / `subset_to_importer`.
    fn packages_restricted_to(
        &self,
        reachable: &std::collections::HashSet<String>,
    ) -> BTreeMap<String, LockedPackage> {
        self.packages
            .iter()
            .filter(|(dep_path, _)| reachable.contains(*dep_path))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Every package reachable from `roots` (dep paths), themselves included.
    pub fn reached_from<'a>(
        &'a self,
        roots: impl IntoIterator<Item = &'a str>,
    ) -> impl Iterator<Item = &'a LockedPackage> {
        let reached = self.transitive_closure(roots);
        self.packages
            .iter()
            .filter(move |(dep_path, _)| reached.contains(*dep_path))
            .map(|(_, pkg)| pkg)
    }

    /// The graph restricted to what some importer reaches. A lockfile can still
    /// carry an entry nothing requests; Yarn 1 and pnpm install none, and the
    /// install drops it through [`Self::retain_reached`], the same walk.
    pub fn reached(&self) -> LockfileGraph {
        self.filter_deps(|_| true)
    }

    /// Whether the lockfile of `kind` that the graph was read from records each package's own
    /// manifest fields: its `peerDependencies`, its `os`/`cpu`, and its `engines`. Without
    /// them they have to come from the packages themselves. Exhaustive, so a new kind has to
    /// answer.
    pub fn records_package_metadata(&self, kind: LockfileKind) -> bool {
        match kind {
            LockfileKind::Yarn => false,
            // Version 1 is from npm 5 and 6.
            LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
                self.npm_header.lockfile_version != Some(1)
            }
            LockfileKind::Aube
            | LockfileKind::Pnpm
            | LockfileKind::YarnBerry
            | LockfileKind::Bun => true,
        }
    }

    /// Whether the lockfile of `kind` that the graph was read from says as much of a package's
    /// manifest as a `target` one does. A package manager goes by its own lockfile: npm and
    /// Bun link no command and run no install script that theirs doesn't have, and pnpm links
    /// no command. pnpm's own only says that there are some, Yarn 2 and later have no install
    /// scripts, and Bun has no `engines`.
    pub fn records_manifests_for(&self, kind: LockfileKind, target: LockfileKind) -> bool {
        match target {
            // Reads the manifest of each package that it has fetched.
            LockfileKind::Yarn => true,
            LockfileKind::Aube | LockfileKind::Pnpm if kind.records_peer_contexts() => true,
            _ => kind.is_npm() && self.records_package_metadata(kind),
        }
    }

    /// The keys of the packages in [`Self::reached`].
    pub fn reached_keys(&self) -> std::collections::HashSet<String> {
        self.reached_by_rows(&self.importers)
    }

    /// Drop every package no importer reaches, in place.
    pub fn retain_reached(&mut self) {
        let reached = self.reached_keys();
        self.packages
            .retain(|dep_path, _| reached.contains(dep_path));
    }

    /// Drop the edges to what a package has in its own tarball, and what only they reach. A
    /// resolve makes none. npm's lockfile lists those copies without a hash, and in pnpm's
    /// each package needs one.
    pub fn unlink_shipped(&mut self) {
        let mut is_changed = false;
        for pkg in self.packages.values_mut() {
            let edges = pkg
                .dependencies
                .keys()
                .chain(pkg.optional_dependencies.keys());
            let shipped: BTreeSet<String> = edges.filter(|it| pkg.ships(it)).cloned().collect();
            pkg.dependencies.retain(|name, _| !shipped.contains(name));
            pkg.optional_dependencies
                .retain(|name, _| !shipped.contains(name));
            is_changed |= !shipped.is_empty();
        }
        if is_changed {
            self.retain_reached();
        }
    }

    /// Every package the `importers` rows reach: by the graph's edges, and
    /// for a graph that records npm's tree, through that tree as Node
    /// follows each edge from where its consumer sits. npm can install one
    /// version at several places, each copy resolving its dependencies from
    /// where it sits, and the graph keeps one copy's edges; the hoisted
    /// linker installs npm's tree, the isolated one the graph's edges.
    fn reached_by_rows(
        &self,
        importers: &BTreeMap<String, Vec<DirectDep>>,
    ) -> std::collections::HashSet<String> {
        let mut reached = self.transitive_closure(
            importers
                .values()
                .flatten()
                .map(|dep| dep.dep_path.as_str()),
        );
        if let Some(through_tree) = npm::reached(importers, &self.packages, &self.npm_tree) {
            reached.extend(through_tree);
        } else {
            self.reach_npm_copies(&mut reached);
        }
        reached
    }

    /// Produce a new `LockfileGraph` containing only the direct deps that match
    /// `keep` and the transitive deps reachable from them.
    ///
    /// Used by `install --prod` to drop `DepType::Dev` roots and everything
    /// only reachable through them, and by `install --no-optional` for optional
    /// deps. The filter runs over every importer's direct-dep list, so workspace
    /// projects behave correctly.
    ///
    /// Packages that are reachable from a retained root through a transitive
    /// chain are kept even if a pruned dev dep also happened to depend on them —
    /// the check is "is this package reachable from any retained root?", not
    /// "was this package introduced by a retained root?".
    pub fn filter_deps<F>(&self, keep: F) -> LockfileGraph
    where
        F: Fn(&DirectDep) -> bool,
    {
        self.filter_importers(|_, dep| keep(dep))
    }

    /// [`Self::filter_deps`] by section: what is installed when only the
    /// sections `wanted` accepts are.
    pub fn filter_sections(&self, wanted: impl Fn(DepType) -> bool) -> LockfileGraph {
        self.filter_importers(|importer, dep| self.is_in_sections(importer, dep, &wanted))
    }

    /// Whether `dep`, a dependency of `importer`, is installed when only the
    /// sections `wanted` accepts are: its own section, or `dependencies` for a
    /// peer that a Bun project requires.
    pub fn is_in_sections(
        &self,
        importer: &str,
        dep: &DirectDep,
        wanted: impl Fn(DepType) -> bool,
    ) -> bool {
        wanted(dep.dep_type)
            || wanted(DepType::Production)
                && self
                    .required_peers
                    .get(importer)
                    .is_some_and(|peers| peers.contains_key(&dep.name))
    }

    /// [`Self::filter_deps`] where `keep` also gets the importer's path.
    pub fn filter_importers(&self, keep: impl Fn(&str, &DirectDep) -> bool) -> LockfileGraph {
        // Filter each importer's DirectDep list.
        let importers: BTreeMap<String, Vec<DirectDep>> = self
            .importers
            .iter()
            .map(|(path, deps)| {
                let filtered: Vec<DirectDep> =
                    deps.iter().filter(|dep| keep(path, dep)).cloned().collect();
                (path.clone(), filtered)
            })
            .collect();

        let reachable = self.reached_by_rows(&importers);
        let packages = self.packages_restricted_to(&reachable);

        LockfileGraph {
            importers,
            packages,
            registries_in_keys: self.registries_in_keys,
            unlinked_members: self.unlinked_members.clone(),
            nested_peers: self.nested_peers.clone(),
            // Preserve the source graph's settings — filter is a
            // structural operation, not a resolution-mode reset.
            // Writing the filtered graph (e.g. from `aube prune`) must
            // emit the same `settings:` header the user chose.
            settings: self.settings.clone(),
            // Overrides are part of the user's resolution intent and
            // should survive structural filters like `aube prune`.
            overrides: self.overrides.clone(),
            // Config checksums describe the inputs that produced the
            // graph, not its shape — a structural filter must carry
            // them through unchanged.
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            // Times follow the same round-trip invariant as settings:
            // filter doesn't change what versions are locked, so the
            // per-package publish timestamps carry through unchanged.
            times: self.times.clone(),
            skipped_optional_dependencies: self.skipped_optional_dependencies.clone(),
            is_unfinished: self.is_unfinished,
            recorded_projects: self.recorded_projects.clone(),
            npm_tree: self.npm_tree.clone(),
            npm_header: self.npm_header.clone(),
            kept_npm_copies: self.kept_npm_copies.clone(),
            unlocked_resolutions: self.unlocked_resolutions.clone(),
            bun_file: self.bun_file.clone(),
            catalogs: self.catalogs.clone(),
            bun_config_version: self.bun_config_version,
            bun_lockfile_version: self.bun_lockfile_version,
            patched_dependencies: self.patched_dependencies.clone(),
            patched_dependency_hashes: self.patched_dependency_hashes.clone(),
            stacked_patches: self.stacked_patches.clone(),
            trusted_dependencies: self.trusted_dependencies.clone(),
            // A runtime pin is its project's intent, same as overrides and
            // catalogs are the workspace's: structural filters carry them.
            runtimes: self.runtimes.clone(),
            extra_fields: self.extra_fields.clone(),
            workspace_extra_fields: self.workspace_extra_fields.clone(),
            required_peers: self.required_peers.clone(),
        }
    }

    /// Drop each catalog entry that no importer's specifier asks for any more.
    /// pnpm records only the others. Bun records every entry the project
    /// declares, so a `bun.lock` keeps them all.
    pub fn drop_unasked_catalog_entries(&mut self, kind: LockfileKind) {
        if kind == LockfileKind::Bun {
            return;
        }
        let direct = self.importers.values().flatten();
        let skipped = self.skipped_optional_dependencies.values().flatten();
        let asked: BTreeSet<(&str, &str)> = direct
            .filter_map(|dep| Some((dep.name.as_str(), dep.specifier.as_deref()?)))
            .chain(skipped.map(|(name, specifier)| (name.as_str(), specifier.as_str())))
            .filter_map(|(name, specifier)| Some((aube_util::pkg::catalog_name(specifier)?, name)))
            .collect();
        self.catalogs.retain(|catalog, entries| {
            entries.retain(|name, _| asked.contains(&(catalog.as_str(), name.as_str())));
            !entries.is_empty()
        });
    }

    /// Produce a new `LockfileGraph` rooted at the importer at
    /// `importer_path`, with its transitive closure preserved and every
    /// other importer dropped. The retained importer is remapped to
    /// `"."` because the consumer installs the result as a standalone
    /// project.
    ///
    /// Used by `aube deploy`: reading the source workspace lockfile
    /// and subsetting it to the deployed package lets a frozen install
    /// in the target reproduce the workspace's exact versions without
    /// re-resolving against the registry. `keep` filters the importer's
    /// direct deps the same way `filter_deps` does, so `--prod` /
    /// `--dev` / `--no-optional` deploys drop the matching roots.
    ///
    /// Returns `None` if `importer_path` is not present in
    /// `self.importers`. Graph-wide metadata (`settings`, `overrides`,
    /// `times`, `catalogs`, `ignored_optional_dependencies`) is copied
    /// verbatim — structural pruning, not a resolution-mode reset.
    /// Callers targeting a non-workspace install may want to clear
    /// workspace-scope fields that would otherwise trigger drift
    /// detection against a rewritten target manifest.
    pub fn subset_to_importer<F>(&self, importer_path: &str, keep: F) -> Option<LockfileGraph>
    where
        F: Fn(&DirectDep) -> bool,
    {
        let src_deps = self.importers.get(importer_path)?;
        let kept: Vec<DirectDep> = src_deps.iter().filter(|d| keep(d)).cloned().collect();

        let (kept, packages) = self.take_out(kept);

        // Per-importer metadata: keep only the retained importer's
        // entry, rekeyed to `.`. The source workspace's other
        // importers are meaningless in a target that has exactly one.
        let mut skipped_optional_dependencies = BTreeMap::new();
        if let Some(skipped) = self.skipped_optional_dependencies.get(importer_path) {
            skipped_optional_dependencies.insert(".".to_string(), skipped.clone());
        }

        let own_runtimes = self.runtimes.get(importer_path).cloned();
        let runtimes = own_runtimes.map(|pins| (".".to_string(), pins));
        let own_fields = self.workspace_extra_fields.get(importer_path).cloned();
        let extra_fields = own_fields.map(|fields| (".".to_string(), fields));

        let mut importers = BTreeMap::new();
        importers.insert(".".to_string(), kept);

        Some(LockfileGraph {
            importers,
            packages,
            registries_in_keys: self.registries_in_keys,
            unlinked_members: self.unlinked_members.clone(),
            nested_peers: self.nested_peers.clone(),
            settings: self.settings.clone(),
            overrides: self.overrides.clone(),
            // The deployed subset inherits the source workspace's
            // config checksums: the same `packageExtensions`/pnpmfile
            // governed the resolution being subsetted.
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            times: self.times.clone(),
            skipped_optional_dependencies,
            is_unfinished: self.is_unfinished,
            // The deployed project's manifest is rewritten, and its rows are
            // filtered, so what is recorded of the source importer describes neither.
            recorded_projects: BTreeMap::new(),
            // The deployed project is linked on its own, so the workspace's
            // tree does not describe it.
            npm_tree: BTreeMap::new(),
            npm_header: self.npm_header.clone(),
            kept_npm_copies: BTreeMap::new(),
            // Its projects and packages go by the workspace's paths and keys.
            unlocked_resolutions: Vec::new(),
            bun_file: Default::default(),
            catalogs: self.catalogs.clone(),
            bun_config_version: self.bun_config_version,
            bun_lockfile_version: self.bun_lockfile_version,
            patched_dependencies: self.patched_dependencies.clone(),
            patched_dependency_hashes: self.patched_dependency_hashes.clone(),
            stacked_patches: self.stacked_patches.clone(),
            trusted_dependencies: self.trusted_dependencies.clone(),
            runtimes: runtimes.into_iter().collect(),
            extra_fields: self.extra_fields.clone(),
            workspace_extra_fields: extra_fields.into_iter().collect(),
            required_peers: self
                .required_peers
                .get(importer_path)
                .map(|peers| (".".to_string(), peers.clone()))
                .into_iter()
                .collect(),
        })
    }

    /// Reject a graph with [`Self::stacked_patches`] for a package manager other than Yarn,
    /// whose `patchedDependencies` have one file for each package.
    pub fn check_for_stacked_patches(&self) -> Result<(), String> {
        if self.stacked_patches.is_empty() {
            return Ok(());
        }
        let packages = self.stacked_patches.iter().map(|(package, files)| {
            let first = self.patched_dependencies.get(package).into_iter();
            let files: Vec<&str> = first.chain(files).map(String::as_str).collect();
            format!("\n  {package} ({})", files.join(", "))
        });
        Err(format!(
            "Yarn applies more than one patch to these packages, and patchedDependencies can \
             only have one for each:{}\nPut the changes to each package into a single patch \
             first.",
            packages.collect::<String>()
        ))
    }

    /// The lockfile's header: everything but the projects and their packages.
    pub fn header(&self) -> LockfileGraph {
        LockfileGraph {
            settings: self.settings.clone(),
            overrides: self.overrides.clone(),
            package_extensions_checksum: self.package_extensions_checksum.clone(),
            pnpmfile_checksum: self.pnpmfile_checksum.clone(),
            ignored_optional_dependencies: self.ignored_optional_dependencies.clone(),
            patched_dependencies: self.patched_dependencies.clone(),
            patched_dependency_hashes: self.patched_dependency_hashes.clone(),
            registries_in_keys: self.registries_in_keys,
            ..Default::default()
        }
    }

    /// Leave in the header only what `other` records too. The rest is one project's
    /// own, where each has a lockfile to itself.
    pub fn keep_shared_header(&mut self, other: &LockfileGraph) {
        fn keep<T: Default + PartialEq>(field: &mut T, other: &T) {
            if field != other {
                *field = T::default();
            }
        }
        keep(&mut self.settings, &other.settings);
        keep(&mut self.overrides, &other.overrides);
        let checksum = &mut self.package_extensions_checksum;
        keep(checksum, &other.package_extensions_checksum);
        keep(&mut self.pnpmfile_checksum, &other.pnpmfile_checksum);
        let ignored = &mut self.ignored_optional_dependencies;
        keep(ignored, &other.ignored_optional_dependencies);
        keep(&mut self.patched_dependencies, &other.patched_dependencies);
        let hashes = &mut self.patched_dependency_hashes;
        keep(hashes, &other.patched_dependency_hashes);
        self.registries_in_keys |= other.registries_in_keys;
    }

    /// Move everything recorded for the importer `from` to the key `to`.
    /// False, and nothing moved, when there is no such importer.
    pub fn rename_importer(&mut self, from: &str, to: &str) -> bool {
        fn rename<T>(map: &mut BTreeMap<String, T>, from: &str, to: &str) -> bool {
            let found = map.remove(from);
            found.map(|v| map.insert(to.to_string(), v)).is_some()
        }
        rename(&mut self.runtimes, from, to);
        rename(&mut self.skipped_optional_dependencies, from, to);
        rename(&mut self.workspace_extra_fields, from, to);
        rename(&mut self.required_peers, from, to);
        rename(&mut self.recorded_projects, from, to);
        rename(&mut self.importers, from, to)
    }

    /// Pass the path of every patch and of every path-based local package (`file:`,
    /// `link:`, `portal:`, `exec:`) through `rebase`, re-keying the package and
    /// every importer and package edge that points at it.
    ///
    /// The resolver and linker keep those paths relative to the workspace
    /// root, while a per-project lockfile (`sharedWorkspaceLockfile=false`)
    /// records them relative to its own project, as pnpm does. This moves a
    /// graph between the two frames.
    pub fn rebase_local_paths(&mut self, rebase: impl Fn(&std::path::Path) -> std::path::PathBuf) {
        for patch in self.patched_dependencies.values_mut() {
            let rebased = rebase(patch.as_ref());
            *patch = aube_util::path::normalize_dep_path(&rebased.to_string_lossy());
        }
        let mut renames: BTreeMap<String, String> = BTreeMap::new();
        for (key, pkg) in &mut self.packages {
            let Some(local) = pkg.local_source.as_mut() else {
                continue;
            };
            let old_base = local.dep_path(&pkg.name);
            let path = match local {
                LocalSource::Directory(p)
                | LocalSource::Tarball(p)
                | LocalSource::Link(p)
                | LocalSource::Portal(p)
                | LocalSource::Exec(p) => p,
                LocalSource::Git(_) | LocalSource::RemoteTarball(_) => continue,
            };
            *path = rebase(path);
            // A peer-context suffix after the base stays as it was. The pnpm
            // reader keeps a transitive-only local under its raw key
            // (`foo@file:../lib.tgz`), which names a different package in
            // each frame, so it takes the hashed key too.
            let rest = key.strip_prefix(&old_base).unwrap_or_else(|| {
                let tail = key.strip_prefix(&format!("{}@", pkg.name)).unwrap_or(key);
                tail.find('(').map_or("", |i| &tail[i..])
            });
            renames.insert(key.clone(), format!("{}{rest}", local.dep_path(&pkg.name)));
        }
        self.rename_packages(renames);
    }

    /// Moves each package to its new key, with every edge that points at it.
    fn rename_packages(&mut self, mut renames: BTreeMap<String, String>) {
        renames.retain(|old, new| old != new);
        if renames.is_empty() {
            return;
        }
        self.packages = std::mem::take(&mut self.packages)
            .into_iter()
            .map(|(key, mut pkg)| {
                let key = match renames.get(&key) {
                    Some(new) => {
                        pkg.dep_path.clone_from(new);
                        new.clone()
                    }
                    None => key,
                };
                for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                    for (name, tail) in edges.iter_mut() {
                        if let Some(new) = renames.get(&format!("{name}@{tail}"))
                            && let Some(new_tail) = new.strip_prefix(&format!("{name}@"))
                        {
                            *tail = new_tail.to_string();
                        }
                    }
                }
                (key, pkg)
            })
            .collect();
        for dep in self.importers.values_mut().flatten() {
            if let Some(new) = renames.get(&dep.dep_path) {
                dep.dep_path.clone_from(new);
            }
        }
        for node in self.npm_tree.values_mut() {
            if let NpmNode::Package(key) = node
                && let Some(new) = renames.get(key)
            {
                key.clone_from(new);
            }
        }
        for place in self.bun_file.places.values_mut() {
            if let Some(new) = renames.get(&place.dep_path) {
                place.dep_path.clone_from(new);
            }
        }
        for unlocked in &mut self.unlocked_resolutions {
            let packages = std::mem::take(&mut unlocked.packages).into_iter();
            let packages = packages.map(|key| renames.get(&key).cloned().unwrap_or(key));
            unlocked.packages = packages.collect();
        }
        let renames = renames.iter();
        let renames: BTreeMap<&str, &str> = renames
            .map(|(old, new)| (without_peers(old), without_peers(new)))
            .collect();
        for (key, time) in std::mem::take(&mut self.times) {
            let key = renames.get(&*key).map_or(key, |new| new.to_string());
            self.times.insert(key, time);
        }
    }

    /// Link each workspace project that something here depends on a copy of, for a package
    /// manager without such copies. A dependency that names the folder itself keeps it.
    pub fn link_project_copies(&mut self) {
        let is_copy = |pkg: &LockedPackage| match &pkg.local_source {
            Some(source @ LocalSource::Directory(_)) => {
                self.project_at(&source.path_posix()).is_some()
            }
            _ => false,
        };
        let mut links = BTreeMap::new();
        let mut link = |name: &str, key: &str| {
            let copy = self.packages.get(key).filter(|pkg| is_copy(pkg))?;
            let link = copy.linked_as(name);
            let key = link.dep_path.clone();
            links.insert(key.clone(), link);
            Some(key)
        };
        let mut linked = self.clone();
        for dep in linked.importers.values_mut().flatten() {
            let specifier = dep.specifier.as_deref().unwrap_or_default();
            if !specifier.starts_with("file:")
                && let Some(key) = link(&dep.name, &dep.dep_path)
            {
                dep.dep_path = key;
            }
        }
        for pkg in linked.packages.values_mut() {
            for edges in [&mut pkg.dependencies, &mut pkg.optional_dependencies] {
                for (name, value) in edges {
                    let target = self.edge_target(name, value);
                    if let Some(key) = target.and_then(|key| link(name, &key)) {
                        *value = key[name.len() + 1..].to_string();
                    }
                }
            }
        }
        if !links.is_empty() {
            linked.packages.extend(links);
            linked.retain_reached();
            *self = linked;
        }
    }

    /// Overlay per-package metadata fields from `prior` onto `self`
    /// for every package that survives in both graphs.
    /// Carries forward fields a fresh resolve may not have — `license`,
    /// `funding` and the `NpmOnly` fields, which the abbreviated packument
    /// (npm corgi) doesn't ship, and the bun-format `configVersion` — so a
    /// re-resolve against the same spec set doesn't lose them.
    ///
    /// Keyed by canonical `name@version`, so a peer-context rewrite
    /// between the old and new graph still lines up. Another package
    /// under that key ([`LockedPackage::is_same_package`]) gets nothing.
    /// `self`'s own values win when set (fresh registry data is
    /// authoritative); `prior`'s fill in only the `None` / empty slots.
    /// Safe to call on any pair of graphs — parsing the old lockfile is
    /// the caller's concern.
    pub fn overlay_metadata_from(&mut self, prior: &LockfileGraph) {
        // Build a canonical `name@version → prior pkg` lookup once so
        // repeated peer-context variants in `self.packages` all hit
        // the same prior entry.
        let prior_index = build_canonical_map(prior);
        for pkg in self.packages.values_mut() {
            // `bun.lock` has no version for a local package. An archive has a hash, which says
            // whether it's still the same. A folder has none, and can have changed.
            let archive = || {
                let key = npm::canonical_key_from_dep_path(&pkg.dep_path);
                let prior = prior.packages.get(&key);
                prior.filter(|prior| prior.integrity.is_some() && pkg.integrity.is_some())
            };
            let prior_pkg = prior_index.get(&pkg.source_key()).copied();
            let prior_pkg = prior_pkg.or_else(archive);
            let Some(prior_pkg) = prior_pkg.filter(|prior| pkg.is_same_package(prior)) else {
                continue;
            };
            if pkg.license.is_unset() && !prior_pkg.license.is_unset() {
                pkg.license = prior_pkg.license.clone();
            }
            if pkg.funding.is_unset() && !prior_pkg.funding.is_unset() {
                pkg.funding = prior_pkg.funding.clone();
            }
            if pkg.npm_only.is_unset() && !prior_pkg.npm_only.is_unset() {
                pkg.npm_only = prior_pkg.npm_only.clone();
            }
            // Per-entry extras (`deprecated`, `optionalPeers`,
            // format-specific fields bun/npm/yarn wrote into the
            // meta block) can't be recovered from a fresh resolve,
            // so carry them forward when the newer graph doesn't
            // already carry its own. `self`-side keys always win.
            for (k, v) in &prior_pkg.extra_meta {
                pkg.extra_meta.entry(k.clone()).or_insert_with(|| v.clone());
            }
            // npm's per-entry verbatim flags aren't repopulated by a
            // fresh corgi resolve (they come from the package's own
            // manifest / the registry's packument flag), so carry them
            // forward to keep the round-trip stable. `self`-side values
            // win when already set.
            if !pkg.has_install_script && prior_pkg.has_install_script {
                pkg.has_install_script = true;
            }
            if !pkg.has_shrinkwrap && prior_pkg.has_shrinkwrap {
                pkg.has_shrinkwrap = true;
            }
            if pkg.deprecated.is_none() && prior_pkg.deprecated.is_some() {
                pkg.deprecated = prior_pkg.deprecated.clone();
            }
            if pkg.bundled_dependencies.is_empty()
                && pkg.bundled_dependencies_declared == BundledDeclaration::Names
            {
                pkg.bundled_dependencies = prior_pkg.bundled_dependencies.clone();
                pkg.bundled_dependencies_declared = prior_pkg.bundled_dependencies_declared;
            }
            // What a tarball ships is known for that very tarball. A copy
            // from one has no hash of its own, so a package that a fresh
            // resolve places doesn't become it.
            if pkg.integrity == prior_pkg.integrity {
                pkg.in_bundle |= prior_pkg.in_bundle;
                if pkg.bundled().is_empty() {
                    pkg.bundled_packages = prior_pkg.bundled_packages.clone();
                }
                if pkg.bun_bundled.is_empty() {
                    pkg.bun_bundled = prior_pkg.bun_bundled.clone();
                }
            }
        }
        let NpmHeader {
            lockfile_version,
            name,
            version,
            // Goes with the packages, which are `self`'s.
            package_extensions_hash: _,
        } = &prior.npm_header;
        let header = &mut self.npm_header;
        // Version 1 says what the packages lack, and these are `self`'s too.
        let later = lockfile_version.filter(|it| *it != 1);
        header.lockfile_version = header.lockfile_version.or(later);
        header.name = header.name.take().or_else(|| name.clone());
        header.version = header.version.take().or_else(|| version.clone());
        self.bun_config_version = self.bun_config_version.or(prior.bun_config_version);
        self.bun_lockfile_version = self.bun_lockfile_version.or(prior.bun_lockfile_version);
        self.registries_in_keys |= prior.registries_in_keys;
        if self.bun_file.places.is_empty() {
            self.bun_file = prior.bun_file.clone();
        }
        // `patched_dependencies` (+ its hash sidecar) is deliberately
        // NOT carried forward: the patch config in the manifest /
        // workspace yaml is authoritative, and the CLI's
        // record-patches pass re-stamps it on every write path. A
        // carry-forward would resurrect entries the user just
        // `patch-remove`d.
        if self.trusted_dependencies.is_none() {
            self.trusted_dependencies = prior.trusted_dependencies.clone();
        }
        // Runtime pins can't be recovered from a fresh package resolve
        // (they come from devEngines resolution, a separate pass), so a
        // re-resolved graph that hasn't re-pinned yet inherits the
        // prior pin. The install driver overwrites it when the
        // devEngines range drifted.
        for (importer, pins) in &prior.runtimes {
            if self.importers.contains_key(importer) && !self.runtimes.contains_key(importer) {
                self.runtimes.insert(importer.clone(), pins.clone());
            }
        }
        if self.extra_fields.is_empty() {
            self.extra_fields = prior.extra_fields.clone();
        }
        for (importer, extra) in &prior.workspace_extra_fields {
            let own = &mut self.workspace_extra_fields;
            if self.importers.contains_key(importer) && !own.contains_key(importer) {
                own.insert(importer.clone(), extra.clone());
            }
        }
    }
}

#[cfg(test)]
mod graph_traversal_tests {
    use super::*;

    /// Build a graph from `(dep_path, [(child_name, child_tail)])` edges. The
    /// package name is parsed off the dep_path (the part before the last `@`,
    /// handling `@scope/name`), matching how real dep_paths encode identity.
    fn graph(edges: &[(&str, &[(&str, &str)])]) -> LockfileGraph {
        let mut g = LockfileGraph::default();
        for (dep_path, deps) in edges {
            let name = dep_path_name(dep_path);
            let mut pkg = LockedPackage {
                name: name.to_string(),
                dep_path: dep_path.to_string(),
                ..Default::default()
            };
            for (child_name, child_tail) in *deps {
                pkg.dependencies
                    .insert(child_name.to_string(), child_tail.to_string());
            }
            g.packages.insert(dep_path.to_string(), pkg);
        }
        g
    }

    /// Package name from a dep_path: everything before the version's `@`
    /// (the LAST `@` for a scoped `@scope/name@1.0.0`).
    fn dep_path_name(dep_path: &str) -> &str {
        let core = dep_path.split(['(']).next().unwrap_or(dep_path);
        match core.rfind('@') {
            Some(0) | None => core,
            Some(i) => &core[..i],
        }
    }

    fn closure_of(g: &LockfileGraph, seeds: &[&str]) -> std::collections::BTreeSet<String> {
        g.importer_closure(seeds.iter().copied())
            .into_iter()
            .collect()
    }

    #[test]
    fn linear_chain_walks_up_to_every_ancestor() {
        // a → b → c ; seed c ⇒ {a, b, c}. The root importer (project) is not a
        // package, so the walk stops at `a`.
        let g = graph(&[
            ("a@1.0.0", &[("b", "1.0.0")]),
            ("b@1.0.0", &[("c", "1.0.0")]),
            ("c@1.0.0", &[]),
        ]);
        assert_eq!(
            closure_of(&g, &["c@1.0.0"]),
            ["a@1.0.0", "b@1.0.0", "c@1.0.0"].map(String::from).into()
        );
    }

    #[test]
    fn diamond_collects_all_importer_paths() {
        // a → b, a → c, b → d, c → d ; seed d ⇒ {a, b, c, d} (both paths).
        let g = graph(&[
            ("a@1.0.0", &[("b", "1.0.0"), ("c", "1.0.0")]),
            ("b@1.0.0", &[("d", "1.0.0")]),
            ("c@1.0.0", &[("d", "1.0.0")]),
            ("d@1.0.0", &[]),
        ]);
        assert_eq!(
            closure_of(&g, &["d@1.0.0"]),
            ["a@1.0.0", "b@1.0.0", "c@1.0.0", "d@1.0.0"]
                .map(String::from)
                .into()
        );
    }

    #[test]
    fn unrelated_subtree_is_excluded_the_bounded_invariant() {
        // The load-bearing property: a seed's closure is its importer subtree
        // ONLY. An unrelated tree (q → r) sharing no path to the seed stays out,
        // no matter how large — so a big project's unrelated deps keep symlink
        // speed.
        let g = graph(&[
            ("root-a@1.0.0", &[("x", "1.0.0")]),
            ("x@1.0.0", &[]),               // the phantom breaker (seed)
            ("q@1.0.0", &[("r", "1.0.0")]), // unrelated top-level subtree
            ("r@1.0.0", &[]),
        ]);
        let closure = closure_of(&g, &["x@1.0.0"]);
        assert_eq!(
            closure,
            ["root-a@1.0.0", "x@1.0.0"].map(String::from).into()
        );
        assert!(!closure.contains("q@1.0.0"));
        assert!(!closure.contains("r@1.0.0"));
    }

    #[test]
    fn cycles_terminate() {
        // a ↔ b mutual dep; seed b ⇒ {a, b}, no infinite loop.
        let g = graph(&[
            ("a@1.0.0", &[("b", "1.0.0")]),
            ("b@1.0.0", &[("a", "1.0.0")]),
        ]);
        assert_eq!(
            closure_of(&g, &["b@1.0.0"]),
            ["a@1.0.0", "b@1.0.0"].map(String::from).into()
        );
    }

    #[test]
    fn leaf_and_missing_seeds_yield_just_the_seed() {
        let g = graph(&[("a@1.0.0", &[("b", "1.0.0")]), ("b@1.0.0", &[])]);
        // `a` has no importer ⇒ closure is just itself.
        assert_eq!(
            closure_of(&g, &["a@1.0.0"]),
            ["a@1.0.0"].map(String::from).into()
        );
        // A seed absent from `packages` is treated as a leaf (matches
        // `transitive_closure`): present in the closure, no importers.
        assert_eq!(
            closure_of(&g, &["ghost@9.9.9"]),
            ["ghost@9.9.9"].map(String::from).into()
        );
    }

    #[test]
    fn scoped_peer_suffixed_dep_paths_reconstruct_correctly() {
        // The child edge value is the dep_path TAIL, so `@scope/pkg`'s importer
        // edge reconstructs as `@scope/pkg@<tail>` — including a peer suffix.
        let g = graph(&[
            ("firebase@10.0.0", &[("@firebase/database", "1.0.0")]),
            ("@firebase/database@1.0.0", &[]),
        ]);
        assert_eq!(
            closure_of(&g, &["@firebase/database@1.0.0"]),
            ["@firebase/database@1.0.0", "firebase@10.0.0"]
                .map(String::from)
                .into()
        );
    }

    /// Attach direct dependencies to `importer_id`, so a graph can carry a
    /// workspace member's own entry point and not just the root's.
    fn with_importer(mut g: LockfileGraph, importer_id: &str, deps: &[&str]) -> LockfileGraph {
        g.importers.insert(
            importer_id.to_string(),
            deps.iter()
                .map(|dep_path| DirectDep {
                    name: dep_path_name(dep_path).to_string(),
                    dep_path: (*dep_path).to_string(),
                    dep_type: DepType::Production,
                    specifier: None,
                })
                .collect(),
        );
        g
    }

    #[test]
    fn depth_is_the_shortest_path_from_a_direct_dep() {
        // shallow@1 → ms@2.1.2 (depth 1); deep@1 → mid@1 → ms@2.0.0 (depth 2).
        let g = with_importer(
            graph(&[
                ("shallow@1.0.0", &[("ms", "2.1.2")]),
                ("deep@1.0.0", &[("mid", "1.0.0")]),
                ("mid@1.0.0", &[("ms", "2.0.0")]),
                ("ms@2.1.2", &[]),
                ("ms@2.0.0", &[]),
            ]),
            ".",
            &["shallow@1.0.0", "deep@1.0.0"],
        );
        let depths = g.dependency_depths();
        assert_eq!(depths.get("shallow@1.0.0"), Some(&0));
        assert_eq!(depths.get("deep@1.0.0"), Some(&0));
        assert_eq!(depths.get("mid@1.0.0"), Some(&1));
        assert_eq!(
            depths.get("ms@2.1.2"),
            Some(&1),
            "the copy under a root direct dep is the shallow one"
        );
        assert_eq!(depths.get("ms@2.0.0"), Some(&2));
    }

    #[test]
    fn a_workspace_members_direct_dep_is_depth_zero() {
        // The regression this guards: seeding from `root_deps()` alone leaves a
        // member's direct dependency unreachable, so hidden-hoist name selection
        // would rank it BELOW every transitive the root can reach — the opposite
        // of what the member's own code resolves.
        let g = with_importer(
            with_importer(
                graph(&[
                    ("express@4.18.2", &[("debug", "2.6.9")]),
                    ("debug@2.6.9", &[]),
                    ("debug@4.3.4", &[]),
                ]),
                ".",
                &["express@4.18.2"],
            ),
            "packages/a",
            &["debug@4.3.4"],
        );
        let depths = g.dependency_depths();
        assert_eq!(depths.get("debug@4.3.4"), Some(&0));
        assert_eq!(depths.get("debug@2.6.9"), Some(&1));
    }

    #[test]
    fn a_dependency_cycle_terminates_and_keeps_the_shortest_depth() {
        // a → b → c → a. Without first-write-wins this never settles.
        let g = with_importer(
            graph(&[
                ("a@1.0.0", &[("b", "1.0.0")]),
                ("b@1.0.0", &[("c", "1.0.0")]),
                ("c@1.0.0", &[("a", "1.0.0")]),
            ]),
            ".",
            &["a@1.0.0"],
        );
        let depths = g.dependency_depths();
        assert_eq!(depths.get("a@1.0.0"), Some(&0));
        assert_eq!(depths.get("b@1.0.0"), Some(&1));
        assert_eq!(depths.get("c@1.0.0"), Some(&2));
    }

    #[test]
    fn an_optional_only_edge_still_yields_a_depth() {
        // Guards this function's contract in isolation, NOT a berry install
        // scenario: `platform::filter_graph` would have GC'd an
        // optional-only-reachable package before any real caller got here, so
        // this graph shape is hand-built on purpose.
        let mut g = with_importer(
            graph(&[("host@1.0.0", &[]), ("native@1.0.0", &[])]),
            ".",
            &["host@1.0.0"],
        );
        g.packages
            .get_mut("host@1.0.0")
            .unwrap()
            .optional_dependencies
            .insert("native".to_string(), "1.0.0".to_string());

        let depths = g.dependency_depths();
        assert_eq!(depths.get("host@1.0.0"), Some(&0));
        assert_eq!(
            depths.get("native@1.0.0"),
            Some(&1),
            "an active optional edge is a real edge and must carry a depth"
        );
    }

    #[test]
    fn a_package_no_importer_reaches_is_absent() {
        // Absent rather than present-with-a-number: the hidden-hoist sort maps
        // absence to "infinitely deep" so it loses every name contest it enters.
        let g = with_importer(
            graph(&[("reachable@1.0.0", &[]), ("orphan@1.0.0", &[])]),
            ".",
            &["reachable@1.0.0"],
        );
        let depths = g.dependency_depths();
        assert_eq!(depths.get("reachable@1.0.0"), Some(&0));
        assert_eq!(depths.get("orphan@1.0.0"), None);
    }
}

#[cfg(test)]
mod section_precedence_tests {
    use super::*;

    fn picked(
        precedence: SectionPrecedence,
        ignored: &[&str],
        members: &'static [&'static str],
    ) -> Vec<(String, String, DepType)> {
        let manifest: aube_manifest::PackageJson = serde_json::from_str(
            r#"{
                "dependencies": {"a": "1", "b": "1", "c": "1", "d": "1"},
                "devDependencies": {"a": "2", "c": "2", "e": "2"},
                "optionalDependencies": {"b": "3", "c": "3", "e": "3"}
            }"#,
        )
        .unwrap();
        let ignored = ignored.iter().map(|name| name.to_string()).collect();
        let mut picked: Vec<_> = declared_dependencies(&manifest, &ignored, precedence, |name| {
            members.contains(&name)
        })
        .map(|dep| (dep.name.clone(), dep.range.clone(), dep.dep_type))
        .collect();
        picked.sort();
        picked
    }

    /// Yarn and Bun keep pnpm's sections and take the range from another: Yarn 1
    /// the first that names a version in pnpm's order, Yarn 2 and later the first
    /// in npm's. Bun's root first loses a declaration to `optionalDependencies`.
    #[test]
    fn yarn_and_bun_take_a_name_s_range_from_their_own_order_of_sections() {
        let manifest: aube_manifest::PackageJson = serde_json::from_str(
            r#"{
                "dependencies": {"star": "*", "empty": "", "own": "1.0.0", "both": "^6.0.0", "devstar": "^6.0.0", "all": "1.0.0"},
                "devDependencies": {"star": "^2.0.0", "empty": "^3.0.0", "own": "^4.0.0", "opt": "^5.0.0", "devstar": "*", "all": "2.0.0"},
                "optionalDependencies": {"opt": "*", "both": "7.0.0", "all": "3.0.0"}
            }"#,
        )
        .unwrap();
        let rows = |precedence| {
            let mut rows: Vec<String> =
                declared_dependencies(&manifest, &BTreeSet::new(), precedence, |_| false)
                    .map(|dep| format!("{} {} {:?}", dep.name, dep.range, dep.dep_type))
                    .collect();
            rows.sort();
            rows
        };
        assert_eq!(
            rows(SectionPrecedence::Pnpm),
            [
                "all 3.0.0 Optional",
                "both 7.0.0 Optional",
                "devstar ^6.0.0 Production",
                "empty  Production",
                "opt * Optional",
                "own 1.0.0 Production",
                "star * Production",
            ]
        );
        assert_eq!(
            rows(SectionPrecedence::Yarn1),
            [
                "all 3.0.0 Optional",
                "both 7.0.0 Optional",
                "devstar ^6.0.0 Production",
                "empty ^3.0.0 Production",
                "opt ^5.0.0 Optional",
                "own 1.0.0 Production",
                "star ^2.0.0 Production",
            ]
        );
        assert_eq!(
            rows(SectionPrecedence::YarnBerry),
            [
                "all 2.0.0 Optional",
                "both 7.0.0 Optional",
                "devstar * Production",
                "empty ^3.0.0 Production",
                "opt ^5.0.0 Optional",
                "own ^4.0.0 Production",
                "star ^2.0.0 Production",
            ]
        );
        assert_eq!(
            rows(SectionPrecedence::Bun.for_importer(".")),
            [
                "all 2.0.0 Optional",
                "both 7.0.0 Optional",
                "devstar * Production",
                "empty ^3.0.0 Production",
                "opt * Optional",
                "own ^4.0.0 Production",
                "star ^2.0.0 Production",
            ]
        );
        assert_eq!(
            rows(SectionPrecedence::Bun.for_importer("packages/a")),
            rows(SectionPrecedence::YarnBerry)
        );
    }

    #[test]
    fn each_name_counts_once_from_its_package_manager_s_section() {
        use DepType::{Dev, Optional, Production};
        let expect = |rows: &[(&str, &str, DepType)]| -> Vec<(String, String, DepType)> {
            rows.iter()
                .map(|(name, range, t)| (name.to_string(), range.to_string(), *t))
                .collect()
        };
        assert_eq!(
            picked(SectionPrecedence::Pnpm, &[], &[]),
            expect(&[
                ("a", "1", Production),
                ("b", "3", Optional),
                ("c", "3", Optional),
                ("d", "1", Production),
                ("e", "3", Optional),
            ])
        );
        assert_eq!(
            picked(SectionPrecedence::Npm, &[], &[]),
            expect(&[
                ("a", "2", Dev),
                ("b", "3", Optional),
                ("c", "2", Dev),
                ("d", "1", Production),
                ("e", "2", Dev),
            ])
        );
        // pnpm removes an ignored optional dependency from every section but
        // `devDependencies`.
        assert_eq!(
            picked(SectionPrecedence::Pnpm, &["b", "e"], &[]),
            expect(&[
                ("a", "1", Production),
                ("c", "3", Optional),
                ("d", "1", Production),
                ("e", "2", Dev)
            ])
        );
        // npm's root links a member under its name whatever declares it, and
        // records the declaration it reads: never a `dependencies` entry that
        // `optionalDependencies` also names.
        assert_eq!(
            picked(SectionPrecedence::Npm, &[], &["a", "b", "e"]),
            expect(&[
                ("a", "1", Production),
                ("b", "3", Production),
                ("c", "2", Dev),
                ("d", "1", Production),
                ("e", "3", Production),
            ])
        );
        // pnpm links a member by `workspace:` only.
        assert_eq!(
            picked(SectionPrecedence::Pnpm, &[], &["a", "b", "e"]),
            picked(SectionPrecedence::Pnpm, &[], &[])
        );
    }
}
