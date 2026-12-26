//! Runtime embedder seam — the per-invocation counterpart to [`Embedder`].
//!
//! [`Embedder`](crate::identity::Embedder) is the *compile-time* embedder
//! profile: branding plus the behavior toggles fixed for the life of the
//! binary. But an embedder (e.g. nub) also computes a handful of values
//! *per project / per invocation* — which override sources apply, whether a
//! pnpm-named file is the active PM's and may be read, the PATH/env overlay
//! that routes lifecycle scripts through a provisioned runtime. A compile-time
//! const cannot carry those. [`EngineContext`] is their home: a process-global
//! struct the embedder populates as a run progresses, which aube's seam
//! read-sites consult.
//!
//! Unlike [`Embedder`] (selected once, at the entry point, before any command
//! runs), the context's fields are computed at *different phases* of a run —
//! some at startup, some after the manifest is parsed, some after settings
//! resolve. So it is backed by a `RwLock` and populated incrementally:
//! [`update_engine_context`] mutates individual fields in place, while
//! [`set_engine_context`] replaces the whole struct. [`engine_context`] returns
//! a snapshot: later updates leave it as it was.
//!
//! **Default = upstream-neutral for every field.** Standalone aube (and any
//! test) that never touches the context gets exactly upstream behavior:
//! [`EngineContext::default`] reproduces it field-for-field. This is the
//! runtime analogue of [`AUBE`](crate::identity::AUBE) being the unset
//! [`Embedder`] fallback.

use crate::named_registry::NamedRegistries;
use crate::overrides::{EmptyRange, KeySyntax, RangeMatching};
use crate::pkg::{MemberPick, PlainRanges};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// See [`EngineContext::jail_env`].
pub type JailEnv = fn(&Path) -> Vec<(OsString, OsString)>;

/// See [`EngineContext::pending_node`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingNode {
    /// `None` for a range: it names no one version until it is downloaded.
    pub version: Option<String>,
    /// What stands for its version in the name builds are filed under
    /// (`<os>-<arch>-node<major>`).
    pub engine: String,
}

/// Command-line platform selection, one entry per axis.
///
/// `None` means the axis was not named on the command line and keeps whatever
/// the config sources resolved. `Some(list)` REPLACES that axis outright —
/// naming `--os` does not disturb `--cpu`. A list may carry `current` (the
/// host's own value) and `*` (accept any value on this axis); both are
/// interpreted downstream by `aube_resolver::platform`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliSupportedArchitectures {
    pub os: Option<Vec<String>>,
    pub cpu: Option<Vec<String>>,
    pub libc: Option<Vec<String>>,
}

impl CliSupportedArchitectures {
    /// Whether any axis was named. Call sites use this to skip the override
    /// entirely rather than reasoning about three `None`s.
    pub fn is_empty(&self) -> bool {
        self.os.is_none() && self.cpu.is_none() && self.libc.is_none()
    }
}

/// What `add` writes to `package.json` where package managers differ (measured
/// on pnpm 10.34, 11.29 and 12.30, npm 11.20 and Bun 1.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AddConvention {
    /// A dependency the project has, named without a version, keeps what it
    /// declares. For a range, the version picked is saved behind the range's
    /// own operator.
    #[default]
    Pnpm,
    /// Such a dependency moves to the newest version its range admits. The
    /// version picked is saved behind the save prefix, unless that reaches
    /// further than the range.
    Npm,
    /// Such a dependency moves to its latest version. A range is saved as typed.
    /// Yarn's way too.
    Bun,
}

/// What a dist-tag stands for while the version it names is too new (measured on npm
/// 10.9 to 12.2, pnpm 10.34 to 12.30, Bun 1.4 and Yarn 4.19) or refused by
/// `trustPolicy`. A version that is deprecated is the last choice everywhere, and none is
/// above the one it names. pnpm 10 goes above it, to a release that `latest` was moved
/// back from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TagStandIn {
    /// The highest version of the same major, a prerelease for a prerelease. Then, for a
    /// release, the highest prerelease of its major. Then, for `latest`, the highest of
    /// a lower major.
    #[default]
    Pnpm,
    /// As [`Self::Pnpm`] without the prerelease for a release: pnpm before 11.28.3.
    Pnpm10,
    /// `latest` where it is lower, or else what `<=<the version>` admits. So a release
    /// can stand for a prerelease.
    Npm,
    /// The highest version of any major, a release for a release. For a prerelease one of
    /// the same channel, which is its first identifier.
    Bun,
    /// For `latest` as [`Self::Npm`]. Yarn takes any other tag at once, which would be a
    /// way around the limit, so those are as [`Self::Pnpm10`].
    Yarn,
}

/// Whose dependencies on one kind of source an install takes, as npm's `allow-git` and
/// its siblings say it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Allow {
    #[default]
    All,
    /// Those the project and its workspace members ask for, and no package's.
    Root,
    None,
}

impl Allow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Root => "root",
            Self::None => "none",
        }
    }
}

/// npm's `allow-git`, `allow-remote`, `allow-file`, and `allow-directory`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllowedSources {
    pub git: Allow,
    /// An archive at a URL.
    pub remote: Allow,
    /// An archive on this disk.
    pub file: Allow,
    pub directory: Allow,
}

/// Which of a project's settings go along to the install of a git dependency's
/// checkout, which its `prepare` needs (measured on npm 10.9 to 12.2, pnpm 10.34 to
/// 12.30 and Yarn 1.22).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckoutSettings {
    /// None. The checkout's files and the user's decide: pnpm 11 and later, Yarn.
    #[default]
    None,
    /// Those that somebody set, ahead of the checkout's own files: npm.
    Set,
    /// Those, and the default registry where nobody set one: pnpm 10 and earlier.
    SetAndRegistry,
}

/// Where the lockfile of a project is that doesn't have it in its own folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockfilePlace {
    /// In this folder of `node_modules`, as the project has `lockfile=false`.
    Kept(PathBuf),
    /// In the folder that `lockfileDir` names, where the paths in it start. A project that is
    /// `alone` has no workspace.
    Moved { dir: PathBuf, alone: bool },
}

/// What becomes of a workspace member whose `package.json` has no name, or an empty one
/// (measured on npm 11 and 12, pnpm 10 to 12, and Bun 1.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NamelessMembers {
    /// It is installed and no sibling can name it: pnpm, which goes by a project's path.
    #[default]
    Kept,
    /// It goes by the name of its folder: npm.
    NamedByFolder,
    /// It is no member, and gets none of its dependencies: Bun.
    LeftOut,
}

/// Which project `.npmrc` files a command inside a workspace reads. Every
/// package manager reads the workspace root's `.npmrc`, whichever member a
/// command targets; they disagree on whether the `.npmrc` of the package the
/// command was RUN from also counts (measured on pnpm 10.34, pnpm 11.28, npm
/// 11.20, Yarn 1.22 and Bun 1.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceNpmrc {
    /// The root `.npmrc`, then the invoking package's own on top: pnpm 10 and
    /// earlier, Yarn 1.
    #[default]
    RootBeneathMember,
    /// The root `.npmrc` alone; a member `.npmrc` is never read: pnpm 11, npm,
    /// Bun.
    RootOnly,
}

/// The YAML writer a pnpm release writes `pnpm-lock.yaml` with. They lay a
/// lockfile out alike and part only on which strings read back as numbers,
/// and so get quoted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PnpmYamlWriter {
    /// The `@zkochan/js-yaml` fork of pnpm 9, 10 before 10.34.10 and 11
    /// before 11.29.0, which pnpm 12 ported before 12.23.0: a number may
    /// carry `_` separators (`1_000`).
    JsYamlFork,
    /// js-yaml 4.3.2, from pnpm 10.34.10: no separators, and a number too
    /// large for a double (`1e400`) is a string.
    JsYaml4,
    /// pnpm 11's own writer, from 11.29.0: no separators, and a sign before a
    /// leading-dot float (`+.5`).
    Pnpm11,
    /// pnpm 12's, from 12.23.0: the fork's separators and pnpm 11's signed
    /// leading-dot float.
    #[default]
    Pnpm12,
}

/// Whose rules supply a peer that nothing on its package's path provides: which
/// version a workspace member's missing peer takes, of those the graph holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PeerHoisting {
    /// pnpm 11 and later. A required peer takes the workspace root's version, else
    /// the highest in range. An optional one takes the root's if in range, else the
    /// highest in range, else the root's. One a package names only in
    /// `peerDependenciesMeta` counts as optional, and a version only the lockfile
    /// holds comes after the tree's.
    #[default]
    Pnpm11,
    /// pnpm 11 before 11.18: as [`Self::Pnpm11`], but an optional peer takes the highest
    /// in range even beside one of the root's.
    EarlyPnpm11,
    /// pnpm 9 and 10. A required peer takes the root's version, else the highest
    /// there is. An optional one takes the highest in range, else the root's. Only
    /// `peerDependencies` counts, and the lockfile's versions rank with the tree's.
    Pnpm10,
    /// npm keeps a peer in range: the root's version if it is, else the highest.
    Npm,
    /// Bun binds the root's version, in range or not.
    Bun,
    /// The peers of an npm, Bun or Yarn lockfile, which sit where it places them.
    /// The copy recorded for a package decides, and no hoisting rule outranks it.
    Placed,
}

impl PeerHoisting {
    /// Whether the workspace root's version provides a member's missing peer ahead
    /// of every other version in the graph.
    pub fn takes_root_first(self, optional: bool, in_range: bool) -> bool {
        match self {
            Self::Pnpm11 => in_range || !optional,
            Self::EarlyPnpm11 | Self::Pnpm10 => !optional,
            Self::Npm => in_range,
            Self::Bun | Self::Placed => true,
        }
    }

    /// Whether these are pnpm's rules, whichever its major.
    pub fn is_pnpm(self) -> bool {
        self.is_pnpm_11() || self == Self::Pnpm10
    }

    /// Whether these are the rules of pnpm 11 or later.
    pub fn is_pnpm_11(self) -> bool {
        matches!(self, Self::Pnpm11 | Self::EarlyPnpm11)
    }
}

/// What a project that misses a peer gets from a dependency that the workspace's root
/// has from a path (`file:`, `link:`) that is no project of the workspace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RootPathPeers {
    /// The root's copy, like any other dependency of the root: pnpm up to 11.17, and
    /// Nub's own projects.
    #[default]
    Copy,
    /// The registry's package in the version of the root's copy, whatever the peer's
    /// range. That of an archive counts only if it is in range: pnpm 11 from 11.18 on.
    Version,
    /// The same, but the version of an archive never counts: pnpm 12.
    FolderVersion,
}

/// Which of its own peers keep a version from being hoisted for a missing optional peer,
/// where the project provides them out of range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CandidatePeers {
    /// None: pnpm up to 11.28.0 and 12.7.
    Unchecked,
    /// Those that no dependency of the package's own stands in for: later releases of
    /// pnpm 11, and 12.8 to 12.14.
    Needed,
    /// All that it declares: pnpm 12.15 and later.
    #[default]
    Declared,
}

/// Which projects below a workspace root are the workspace's. One that isn't
/// installs by itself, with a lockfile of its own (measured on pnpm 10.34 to 12.30,
/// npm 10 and 11, Yarn 1.22 and Bun 1.5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorkspaceMembership {
    /// Every one, listed or not: pnpm 10, 11 before 11.27.1 and 12 before 12.6.0.
    #[default]
    EveryProject,
    /// Those that the nearest workspace above them lists: pnpm since, Bun, Yarn 1.
    ListedByNearest,
    /// Those that any workspace above them lists, past nearer ones that don't: npm.
    ListedByAny,
    /// Those, and the ones that a project of the workspace lists in turn: Yarn 2 and
    /// later.
    ListedInTurn,
    /// None, not even the root: pnpm's `--ignore-workspace`. The workspace's safeguards
    /// still apply, as they do to a project that it doesn't list.
    NoProject,
}

/// An embedder's list of `packageExtensions`, `selector -> body` with npm's and
/// Yarn's camelCase bodies.
#[derive(Clone, Copy, Debug)]
pub struct BundledPackageExtensions {
    /// Its text, which tells one release of the list from another.
    pub source: &'static str,
    /// Parses it, which an install that finds its tree up to date never does.
    pub entries: fn() -> &'static BTreeMap<String, serde_json::Value>,
}

/// Per-invocation values an embedder computes and hands to aube.
///
/// Every field defaults to aube's upstream behavior, so an unset context is
/// behavior-neutral. Populated incrementally across a run's phases via
/// [`update_engine_context`] (field-level) or [`set_engine_context`]
/// (whole-struct replace).
#[derive(Clone, Debug)]
pub struct EngineContext {
    /// Replacement dependency-override source. `Some(map)` makes the supplied
    /// map the *sole* override source — `PackageJson::overrides_map` returns it
    /// verbatim instead of folding the manifest's `resolutions` /
    /// `pnpm.overrides` / top-level `overrides` with the built-in precedence.
    /// `None` (default) leaves upstream behavior untouched (fold every source).
    ///
    /// The embedder seam for tools that scope which override dialects apply per
    /// project (e.g. honoring only the active package manager's native field).
    /// aube assigns no policy — it consumes whatever map the embedder computed,
    /// typically from `PackageJson::tagged_overrides`.
    pub embedder_overrides: Option<crate::overrides::OverrideMap>,

    /// Where a command that adds an override writes it. A tool that scopes
    /// [`embedder_overrides`](Self::embedder_overrides) sets the home its scope
    /// reads, or the new override would never apply.
    pub overrides_home: OverridesHome,

    /// Whether Bun's top-level `trustedDependencies` array contributes to the
    /// lifecycle build allowlist. `true` (default) preserves upstream behavior
    /// — `trustedDependencies` unions into the allowlist. `false` makes
    /// `PackageJson::trusted_dependencies` return an empty list, for embedders
    /// whose active package manager ignores the field (every PM except Bun, and
    /// Bun itself from the version that dropped it).
    pub trusted_dependencies_honored: bool,

    /// Whether every runtime a project declares is downloaded (`Some(true)`) or
    /// none (`Some(false)`), as pnpm's `runtimeOnFail` can say. `None` (default)
    /// leaves it to the `onFail` of each entry. A lockfile records the runtimes
    /// that are downloaded, so this decides which of its pins are current.
    pub runtime_downloads: Option<bool>,

    /// Whether aube reads the *branded pnpm* config-compat surface. `true`
    /// (default) is upstream behavior: aube consults pnpm's surfaces alongside
    /// its own. This single posture drives all three pnpm-branded read-sites
    /// together —
    ///
    /// 1. `pnpm-workspace.yaml` is included in the workspace-yaml candidate
    ///    list (probed/read for workspace settings);
    /// 2. the `pnpm` `package.json` config namespace is consulted (folded with
    ///    the tool's own `aube.*` namespace);
    /// 3. pnpm's global `~/.config/pnpm/auth.ini` is read and its tokens
    ///    merged.
    ///
    /// The actual branded values (`"pnpm-workspace.yaml"`, the `"pnpm"`
    /// namespace) are aube's own compiled-in pnpm-compat knowledge; this bool
    /// only *gates* whether they apply. An embedder whose active PM isn't pnpm
    /// sets `false`: under a non-pnpm incumbent those pnpm-named surfaces are
    /// another tool's state and must not be read (a name-based policy). The
    /// tool's own branded YAML/namespace, `.npmrc`, and `npmrcAuthFile`
    /// sources are unaffected.
    ///
    /// NOTE: this posture gates only the PROJECT-scoped pnpm surfaces (the
    /// workspace yaml + the `pnpm` package.json namespace). The GLOBAL /
    /// user-scope pnpm-named files (`<configDir>/config.yaml` and
    /// `<configDir>/auth.ini`) are gated by the separate
    /// [`read_pnpm_global_config`](Self::read_pnpm_global_config) posture. The
    /// two gates are separate because the files are loaded through different
    /// paths; an embedder may still derive both from the active project identity.
    pub read_branded_pnpm_config: bool,

    /// Whether the project's pnpm takes settings from the `pnpm` object in
    /// `package.json`, where
    /// [`read_branded_pnpm_config`](Self::read_branded_pnpm_config) reads
    /// pnpm's files at all. One there replaces the workspace file's as a whole.
    /// pnpm 11 stopped reading them. What a command records goes by this too.
    /// Which builds `package.json` approves or turns down counts under every
    /// pnpm: see `PackageJson::build_policy_objects`. What counts in the
    /// workspace file is `aube_manifest::workspace::yaml_setting_counts`.
    pub pnpm_reads_manifest: bool,

    /// What a dependency on a plain range gets where the project doesn't set
    /// `linkWorkspacePackages`. npm, Yarn 1, Bun and pnpm 8 link the workspace
    /// member that meets it; pnpm 9 and later take the registry's package.
    pub plain_ranges: PlainRanges,

    /// Whether that member is linked where the registry has a newer version in
    /// the range, unless the project sets `preferWorkspacePackages`.
    pub member_pick: MemberPick,

    /// What becomes of a workspace member without a name.
    pub nameless_members: NamelessMembers,

    /// Where the lockfile of a project is that doesn't have it in its own folder. `None`
    /// as a whole (default): every project does, and one without a lockfile records no
    /// versions, so the next install picks them again.
    pub lockfile_place: Option<fn(&Path) -> Option<LockfilePlace>>,

    /// Whether an install checks the versions its lockfile holds against a
    /// `minimumReleaseAge` that the project or the user set, as pnpm 11 and 12
    /// do. Elsewhere the limit applies as a version is picked, and a lockfile
    /// is taken as it is.
    pub checks_locked_versions: bool,

    /// Whether CI freezes the lockfile under `preferFrozenLockfile: true` as well.
    /// pnpm 11 and 12 do, since that is their default. pnpm 10 only prefers it.
    pub ci_freezes_preferred_lockfile: bool,

    /// Whether the variable of a CI service that doesn't set `CI`, such as `TF_BUILD` on
    /// Azure Pipelines, means CI ([`is_ci`](crate::env::is_ci)). The project's pnpm says
    /// which variables do.
    pub vendor_variables_mean_ci: bool,

    /// What a git dependency's checkout takes from the project's settings.
    pub checkout_settings: CheckoutSettings,

    /// Whether aube reads pnpm's GLOBAL / user-scope pnpm-named config files:
    /// `<configDir>/config.yaml` (pnpm v11's global settings file) and
    /// `<configDir>/auth.ini` (pnpm's global auth file). `true` (default)
    /// preserves upstream behavior — standalone aube IS a pnpm-compatible PM
    /// and reads pnpm's global config unconditionally.
    ///
    /// This is deliberately separate from
    /// [`read_branded_pnpm_config`](Self::read_branded_pnpm_config). That
    /// posture gates the PROJECT-scoped pnpm surfaces, while this one gates
    /// pnpm-named user files loaded by the global readers. An embedder can keep
    /// the upstream unconditional behavior or set this from its own identity
    /// policy. Nub enables it only for a provable pnpm-v11+ incumbent; its
    /// global writes remain neutral and are a separate write-path concern.
    pub read_pnpm_global_config: bool,

    /// Whether LAYOUT settings — the ones flagged `layout = true` in
    /// `settings.toml`: `nodeLinker`, the hoisting family, `modulesDir`, and
    /// the virtual-store directories — may resolve from the workspace-YAML
    /// source family (the project workspace yaml and pnpm's global
    /// `config.yaml`). `true` (default) preserves upstream aube behavior:
    /// every declared source applies to every setting.
    ///
    /// DISTINCT from [`read_branded_pnpm_config`](Self::read_branded_pnpm_config),
    /// which decides whether those pnpm-named FILES are read at all. This one
    /// is per-AXIS rather than per-file: an embedder whose compatibility
    /// guarantee covers version resolution, module resolution, and the
    /// lockfile — but NOT how `node_modules` is physically arranged — sets
    /// this `false` so a mirrored PM's YAML still supplies resolution config
    /// while layout stays the embedder's own axis. Every other source
    /// (`.npmrc`, env, CLI, embedder defaults, project config) is unaffected,
    /// so the same keys keep working from the neutral surfaces.
    pub read_layout_from_workspace_yaml: bool,

    /// Whether aube honors bare `pnpm_config_<registry-client-key>` /
    /// `PNPM_CONFIG_<REGISTRY_CLIENT_KEY>` environment variables on the
    /// registry-client config track — the default `registry`, the proxies,
    /// the TLS knobs, `maxsockets`, `local-address`. `false` (default)
    /// preserves upstream aube behavior: only `npm_config_*` / `NPM_CONFIG_*`
    /// set these registry-client keys, and the `pnpm_config_` prefix is
    /// stripped solely for `//`-scoped per-URI auth keys.
    ///
    /// pnpm REVERSED its env-var convention at v11: pnpm ≤10 reads
    /// `npm_config_*` and ignores `pnpm_config_*`; pnpm 11 reads
    /// `pnpm_config_*` / `PNPM_CONFIG_*` (its general settings env, see
    /// pnpm's `config/reader/src/env.ts`) and ignores `npm_config_*`. An
    /// embedder whose active PM is provably **pnpm v11+** sets this `true`
    /// so the registry-client track mirrors pnpm 11; under any earlier pnpm,
    /// any other PM, nub identity, or standalone aube it stays `false`.
    ///
    /// Scope note: this gates ONLY the registry-client track in
    /// `aube-registry`. The GENERIC settings family (`aube-settings`, e.g.
    /// `pnpm_config_auto_install_peers`) has its own `pnpm_config_*` aliases
    /// gated separately by [`read_branded_pnpm_config`](Self::read_branded_pnpm_config).
    /// pnpm 11's env reader requires a strictly snake_case suffix, so the
    /// `//`-auth and `@scope:registry` forms are NOT readable via
    /// `pnpm_config_*` on pnpm 11 — only the bare single/`_`-joined keys are.
    pub read_pnpm_config_env_registry: bool,

    /// Whether project/user `.npmrc` files are read for *settings* only through
    /// pnpm 11's auth/registry/network allowlist, dropping every
    /// layout/behavior key. `false` (default) preserves upstream behavior — the
    /// open key space, where any setting is readable from `.npmrc` (pnpm ≤10 /
    /// npm semantics, which standalone aube mirrors).
    ///
    /// pnpm reversed how it reads a project `.npmrc` at v11: v9/v10 read every
    /// setting from `.npmrc`; v11 reads ONLY the auth/registry/network allowlist
    /// (`isNpmrcReadableKey`, pnpm `config/reader/src/localConfig.ts:189-198`:
    /// `@…`/`//…`-scoped keys, the npm-auth family, and the proxy/TLS keys) from
    /// `.npmrc` and takes every layout/behavior setting from
    /// `pnpm-workspace.yaml`/`config.yaml` instead. An embedder whose active PM
    /// is provably **pnpm v11+** sets this `true` so the *settings* view of
    /// `.npmrc` matches pnpm 11; under any earlier pnpm, any other PM, nub
    /// identity, or standalone aube it stays `false`.
    ///
    /// Scope note: this gates ONLY the settings-facing `.npmrc` readers
    /// (`load_npmrc_entries` / `load_npmrc_entries_split`, feeding
    /// `aube_settings`). The registry-client auth track
    /// (`NpmConfig::load`) walks `.npmrc` on its own path and is unaffected —
    /// it already extracts only auth/registry/network keys, which are exactly
    /// the keys the allowlist keeps, so auth resolution is identical with the
    /// posture on or off.
    pub npmrc_settings_allowlist: bool,

    /// pnpm's settings that no file and no variable sets in this project, by name: its
    /// package manager has no such setting and can't use the lockfile that comes out.
    pub pnpm_only_settings: &'static [&'static str],

    /// Whether a trusted `.npmrc` expands `${VAR}` as pnpm 11 does: an unset
    /// variable reads as empty, and `${VAR-default}` / `${VAR:-default}`
    /// supply a value. `false` (default) is npm's and pnpm 10's reading, where
    /// an unset `${VAR}` stays as written.
    pub npmrc_lossy_env: bool,

    /// Whose rules a resolve hoists missing peers by. An embedder mirroring another
    /// package manager names it here.
    pub peer_hoisting: PeerHoisting,

    /// Whether the project turned on npm's `legacy-peer-deps`. As far as a resolve and
    /// npm's lockfile go, no package and no project has peers then: none is installed or
    /// checked. A package finds whatever npm's tree has under the peer's name, in any
    /// version, which the isolated layout links (`aube_lockfile::npm::link_peers`).
    pub legacy_peer_deps: bool,

    /// Whether the project turned on npm's `install-links`, which copies a `file:` folder and
    /// installs what it depends on as for any package. npm still links some of them
    /// (`aube_lockfile::npm::links_folder`).
    pub npm_copies_folders: bool,

    /// Whether a path that the workspace's root depends on counts for the other
    /// projects. An embedder mirroring pnpm sets [`Self::pnpm_root_path_peers`].
    pub root_path_peers: RootPathPeers,

    /// Whether a range takes the version that the project's pnpm would give it, see
    /// [`crate::VersionWeights`]. Otherwise it takes any that the tree has already.
    pub weighs_versions: bool,

    /// Whether a range takes a `latest` it admits although that release is
    /// deprecated and it admits another that isn't, as in Bun before 1.4.4 and in the
    /// releases of pnpm without [`Self::pnpm_passes_deprecated`]. npm passes it over.
    pub takes_deprecated_latest: bool,

    /// What a dist-tag stands for while the version it names is too new.
    pub tag_stand_in: TagStandIn,

    /// Whether the lockfile takes the SSH address of a hosted Git repository
    /// that only SSH reached, as pnpm 9 to 11 do. pnpm 12 records the HTTPS one
    /// for every machine, for a dependency declared by its SSH address too, and
    /// leaves SSH to Git's `insteadOf`; an embedder mirroring it sets it `false`.
    pub records_ssh_git_remote: bool,

    /// Whether the lockfile pins an annotated tag of a GitHub repository by the tag's
    /// own id, as Bun does: it fetches the archive by the tag's name, and GitHub names
    /// the root folder by that id. A clone lands on the commit, as everywhere else.
    pub pins_github_tag_ids: bool,

    /// The pnpm the project declares, a version or a range, which decides what
    /// its workspace yaml may hold: pnpm 12 added `permissions`, `include` and
    /// `catalog.entries` release by release. `None` reads all of them.
    pub declared_pnpm: Option<aube_semver::Range>,

    /// Whether a run that skips the pnpmfile (`ignorePnpmfile`) leaves the
    /// lockfile's recorded `pnpmfileChecksum` standing, as pnpm 11 does. pnpm
    /// 10 compares it against no checksum, so a frozen install fails; an
    /// embedder mirroring a pnpm 9 or 10 incumbent sets it `false`.
    pub ignored_pnpmfile_keeps_checksum: bool,

    /// Whether a `pnpm-lock.yaml` has the checksums of pnpm 9 and older, of each patch,
    /// the `packageExtensions` and the pnpmfile. pnpm 10 changed all of them, and either
    /// refuses a frozen install with the other's; an embedder mirroring pnpm 9 sets it.
    pub pnpm_9_checksums: bool,

    /// Whether a `pnpm-lock.yaml` names a patch's file beside its hash, as pnpm 9
    /// and 10 write and require it. pnpm 11 reads that and writes the hash alone;
    /// an embedder mirroring it sets it `false`.
    pub patches_record_path: bool,

    /// Whether `pnpmfileChecksum` covers a project pnpmfile that is also the
    /// global one, as pnpm 11 does. pnpm 10 loads such a file once, as the
    /// global, and leaves it out; an embedder mirroring a pnpm 9 or 10
    /// incumbent sets it `false`.
    pub global_pnpmfile_duplicate_hashed: bool,

    /// Whether `lockfileDir` moves the pnpmfiles a project names, as it always moves
    /// the default one. pnpm 12 looks for those in the project's folder; an embedder
    /// mirroring it sets it `false`.
    pub lockfile_dir_moves_named_pnpmfiles: bool,

    /// Whether `list` at the root of a workspace covers every project, as in pnpm 11
    /// and later. pnpm 10 lists the root alone; an embedder mirroring a pnpm 9 or 10
    /// incumbent sets it `false`.
    pub list_covers_workspace: bool,

    /// Whether `--frozen-lockfile` installs a `pnpm-lock.yaml` that no longer
    /// matches a `file:` package's manifest, as pnpm does before 11.28.7.
    /// Refusing it is the default.
    pub frozen_accepts_local_drift: bool,

    /// Whether a plain install compares a `file:` folder with its row in `bun.lock`, as
    /// Bun does from 1.4.4 on. Before, the row stayed as it was first recorded; an
    /// embedder mirroring such a release sets it `false`.
    pub bun_compares_folders: bool,

    /// Whether `pnpm-lock.yaml` records a package's `engines` as pnpm 9 to
    /// 11 do: every entry of the declared value but a `*` one, so a legacy
    /// array is recorded by index (`{'0': node >= 0.8}`), a string by
    /// character, and a number or a nested map as declared. pnpm 12 records
    /// only the string ranges of the object form, which is the default.
    pub pnpm_engines_verbatim: bool,

    /// Whether `pnpm-lock.yaml` records a declared empty
    /// `bundledDependencies: []`, as pnpm before 11.19.0 does. Later pnpm
    /// records only names or `true`, which is the default.
    pub pnpm_records_empty_bundled_dependencies: bool,

    /// Whether a project in `pnpm-lock.yaml` has `dependencies`,
    /// `optionalDependencies`, `devDependencies`, and `dependenciesMeta` first and in
    /// this order, as pnpm 9 writes them. Later pnpm sorts all keys of a project by
    /// name, which is the default.
    pub pnpm_puts_dependencies_first: bool,

    /// The writer the declared pnpm writes `pnpm-lock.yaml` with. The newest,
    /// pnpm 12's, is the default.
    pub pnpm_yaml_writer: PnpmYamlWriter,

    /// The ways the project's package manager may select among the overrides
    /// that match one dependency, which decide the specifier its lockfile
    /// records. Every pnpm's when no version is known, as any may have written
    /// the lockfile. Resolution applies the first.
    pub override_selections: &'static [crate::overrides::OverrideSelection],

    /// Whether a list setting's plain `key=value` line in a `.npmrc` file is
    /// one element, as npm's `ini` reads it and pnpm keeps it:
    /// `public-hoist-pattern=a,b` is the single pattern `a,b`. An embedder
    /// playing pnpm sets it; off, the value splits on its commas.
    pub npmrc_lists_verbatim: bool,

    /// Whether the invoking package's `.npmrc` layers over the workspace
    /// root's; see [`WorkspaceNpmrc`]. Both layers are project-scope, so both
    /// keep the project trust tier.
    pub workspace_npmrc: WorkspaceNpmrc,

    /// Whose rule finds the user's `.npmrc`, where a login is read from and saved to.
    pub npmrc_home: crate::home::NpmrcHome,

    /// Which projects below a workspace root are the workspace's.
    pub workspace_membership: WorkspaceMembership,

    /// Whether a `pnpm-workspace.yaml` marks a workspace's root where its settings are
    /// not read. An embedder that has picked the project by such a file sets it, so that
    /// the engine doesn't pick another when the root turns out to be no pnpm project.
    pub pnpm_yaml_marks_workspaces: bool,

    /// The directory the command was invoked from, after `--dir`/`-C`, which
    /// decides the invoking package for [`WorkspaceNpmrc::RootBeneathMember`].
    /// Recorded once by the embedder because filtered and recursive commands
    /// later chdir into each member they visit. `None` falls back to the
    /// process cwd at read time.
    pub invocation_dir: Option<std::path::PathBuf>,

    /// Whether aube reads Yarn Berry's `.yarnrc.yml` config surface and
    /// translates the subset that maps cleanly onto the existing npmrc-shaped
    /// registry/settings model. `false` (default) preserves upstream aube
    /// behavior. Embedders such as nub set this only when Yarn is the active
    /// incumbent; under nub identity or another PM, Yarn-named config is
    /// another tool's state and must not be read.
    pub read_yarn_config: bool,

    /// Whether the incumbent Yarn is *classic* (v1), gating the classic
    /// `.yarnrc` reader. `false` (default) preserves upstream behavior. Only
    /// meaningful when [`read_yarn_config`](Self::read_yarn_config) is `true`:
    ///
    /// - Classic Yarn (v1) reads `.yarnrc`; Yarn Berry (v2+) abandoned it and
    ///   reads only `.yarnrc.yml`. A Berry project can carry a stray legacy
    ///   `.yarnrc` that Berry itself ignores, so reading it under a Berry
    ///   incumbent silently diverges from Yarn (wrong registry/auth).
    /// - The Berry `.yarnrc.yml` surface is gated by `read_yarn_config` alone
    ///   and is unaffected by this flag; only the classic `.yarnrc` path
    ///   additionally requires `yarn_is_classic`.
    ///
    /// Embedders set this `true` only when the active Yarn is provably classic
    /// (v1). The embedder owns the classic-vs-Berry classification — aube
    /// assigns no policy.
    pub yarn_is_classic: bool,

    /// Whether the project's Yarn installs with its `pnpm` linker, which unlike the one
    /// for `node_modules` keeps a required package that doesn't run on this machine. The
    /// setting has no say in the layout here.
    pub yarn_links_as_pnpm: bool,

    /// Whether aube honors Bun's `BUN_CONFIG_REGISTRY` / `BUN_CONFIG_TOKEN`
    /// install/registry environment variables, translating them onto the
    /// existing npmrc-shaped registry/token settings. `false` (default)
    /// preserves upstream aube behavior. Embedders such as nub set this only
    /// when Bun is the active incumbent; under nub identity or another PM,
    /// Bun-named config is another tool's state and must not be read.
    ///
    /// Bun's semantics (mirrored here): `BUN_CONFIG_REGISTRY` sets the default
    /// registry and is checked *before* `NPM_CONFIG_REGISTRY` /
    /// `npm_config_registry` (so it outranks them); `BUN_CONFIG_TOKEN` sets the
    /// default registry's auth token, checked before `NPM_CONFIG_TOKEN` /
    /// `npm_config_token`. Only these two — the high-impact CI-credentials
    /// pair — are mapped; the wider `BUN_CONFIG_*` install-behavior family
    /// (retry counts, lockfile toggles, …) is not honored.
    ///
    /// It also gates a workspace's top-level `catalog` and `catalogs`, which
    /// only Bun reads.
    pub read_bun_config: bool,

    /// Whether manifest-root map settings owned by an embedder whose
    /// `manifest_namespace` is empty are read as the tool's native config
    /// surface. `false` (default) preserves upstream behavior and keeps
    /// top-level extension keys inert unless a specific cross-tool reader
    /// owns them. Embedders such as nub set this only under their own project
    /// identity, so root-native config is not accidentally honored while
    /// mirroring another package manager.
    pub read_manifest_root_config: bool,

    /// Whether the cwd-default `.pnpmfile` is detected and the `pnpmfile` /
    /// `globalPnpmfile` settings are read. `true` (default) is upstream. An
    /// embedder under a non-pnpm incumbent sets `false`: a pnpmfile is
    /// another tool's resolution-shaping config and is not honored. A path
    /// named on the command line is unaffected.
    pub pnpmfile_default_enabled: bool,

    /// Additional user-scope `.npmrc`-shaped entries supplied by an embedder.
    /// Empty by default. [`synthetic_npmrc_wins`](Self::synthetic_npmrc_wins)
    /// ranks them against the real files.
    pub synthetic_user_npmrc_entries: Vec<(String, String)>,

    /// Additional project-scope `.npmrc`-shaped entries supplied by an
    /// embedder. Empty by default. They outrank the synthetic user ones.
    pub synthetic_project_npmrc_entries: Vec<(String, String)>,

    /// Whether the synthetic entries outrank every real `.npmrc`, the project's
    /// included, as Bun's `bunfig.toml` files do since 1.4. `false` (default)
    /// puts them all below the user's `.npmrc`, as Bun did before. A minimum
    /// release age ranks the same either way: the project's synthetic one below
    /// the project's `.npmrc` and above the user's, the user's below both.
    pub synthetic_npmrc_wins: bool,

    /// Project-scoped settings supplied directly by an embedder. Unlike
    /// [`synthetic_project_npmrc_entries`](Self::synthetic_project_npmrc_entries),
    /// these feed only the typed settings resolver, never the registry client.
    /// They occupy the project-config tier below CLI/environment and above file
    /// and global sources. Empty by default, preserving standalone behavior.
    pub project_config_settings: Vec<(String, String)>,

    /// Per-axis platform selection supplied on the command line
    /// (`--os` / `--cpu` / `--libc`). An axis set here REPLACES whatever the
    /// config sources resolved for that axis; an axis left `None` keeps the
    /// config value. This is an override rather than another source in the
    /// union because the two answer different questions: the config homes say
    /// what a project supports, the flags say what THIS invocation should
    /// fetch — and a union can only ever widen. Never written back to a config
    /// file; a flagged install leaves the project's files untouched. Reaches
    /// every filter site through
    /// `commands::install::settings::effective_supported_architectures`, which
    /// is the single funnel they all share. Default-empty preserves standalone
    /// behavior.
    pub cli_supported_architectures: CliSupportedArchitectures,

    /// PATH entries prepended (in order, ahead of the existing PATH) to every
    /// lifecycle spawn. An embedder places a runtime shim dir first so a bare
    /// `node` in a build script resolves to the augmented runtime. Default
    /// empty = no-op. The embedder owns the *source*; aube copies it into
    /// `ScriptSettings` at settings-resolution time and the spawn path composes
    /// it onto PATH.
    pub path_prepends: Vec<PathBuf>,

    /// Environment overlay applied verbatim to every lifecycle spawn (set last,
    /// so it outranks the settings-derived keys). Generic by design — aube
    /// assigns no meaning to the keys; an embedder fills it to route scripts
    /// through a provisioned/augmented runtime (e.g. point `NODE` at a shim,
    /// pin `npm_node_execpath`, inject a preload via `NODE_OPTIONS`). Default
    /// empty = behavior-preserving.
    pub env_overlay: Vec<(OsString, OsString)>,

    /// Like [`env_overlay`](Self::env_overlay), but only for the scripts of
    /// dependencies, not for those of the root project and its members.
    pub dep_env: Vec<(OsString, OsString)>,

    /// Further variables for scripts in the build jail. Their `HOME` is a temporary
    /// folder, so an embedder names here what it keeps in the real one. An install that
    /// runs such a script calls this once, outside the jail, with the project's folder.
    /// `None` (default) adds nothing.
    pub jail_env: Option<JailEnv>,

    /// A directory holding a resolvable `node`, supplied by an embedder that
    /// owns Node provisioning itself (`Embedder::runtime_switching = false`) and
    /// therefore leaves aube's runtime resolver inert. When the resolver
    /// produced no switch, [`crate::runtime`]'s spawn helpers fall back to this
    /// so a fetched-bin `exec node` shebang, a dlx/create child, and node-program
    /// spawns still resolve `node` on a machine with no system `node` on PATH.
    ///
    /// Distinct from [`path_prepends`](Self::path_prepends): that reaches only
    /// the LIFECYCLE-script overlay, which the transient bin-exec paths (dlx /
    /// create / `nubx <tool>`) never touch. This reaches those paths through the
    /// runtime helpers instead. `None` (default) = upstream behavior — the
    /// resolver owns node discovery — byte-identical for standalone aube.
    pub runtime_node_dir: Option<PathBuf>,

    /// The node executable the embedder provisioned. Pins `NODE` /
    /// `npm_node_execpath` on runtime-spawned children when the resolver didn't
    /// switch, so those stay the embedder's provisioned node instead of falling
    /// back to an ambient PATH `node` (absent on a node-less machine). `None`
    /// (default) keeps the ambient-`node` fallback — upstream behavior.
    pub runtime_node_bin: Option<PathBuf>,

    /// The version of that node, bare (`22.15.0`, no `v`). Same provenance as
    /// [`runtime_node_bin`](Self::runtime_node_bin) — an embedder that owns Node
    /// provisioning already holds it, so aube neither probes nor re-derives it.
    /// `engines::effective_node_version` consults this at the resolver's tier:
    /// below an explicit `node-version` `.npmrc` override (pnpm's
    /// validation-only knob), above the ambient `node --version` PATH probe.
    ///
    /// Load-bearing beyond the `engines.node` check: this version's major is the
    /// GVS engine fingerprint (`<os>-<arch>-node<major>`) folded into the
    /// virtual-store path of every subtree containing a build-allowed package.
    /// Under `runtime_switching = false` the resolver is inert, so without this
    /// the fingerprint would record the ambient shell node while lifecycle
    /// scripts compiled against the embedder's — two majors sharing one store
    /// entry. `None` (default) keeps the PATH probe — upstream behavior.
    pub runtime_node_version: Option<String>,

    /// The Node the project pins, while this machine doesn't have it yet.
    /// `engines` are checked against it, and builds are filed under it, rather than
    /// the Node on `PATH`, which neither the project nor a script runs on: the first
    /// `node` of a script downloads it. `None` (default) when there is no such pin.
    pub pending_node: Option<PendingNode>,

    /// Replacement lifecycle `npm_config_user_agent` product token. `None`
    /// (default) falls back to the compile-time [`Embedder::user_agent`] —
    /// standalone aube reports `aube/<version>`. An embedder sets `Some` when
    /// the product string is genuinely *runtime*: nub emits a per-mode UA
    /// embedding the project's RESOLVED node version (e.g.
    /// `pnpm/x nub/x node/vX`), which can't be a compile-time literal. Read at
    /// the lifecycle-UA seam in `aube-scripts`.
    ///
    /// [`Embedder::user_agent`]: crate::identity::Embedder::user_agent
    pub lifecycle_user_agent_product: Option<String>,

    /// Whose way `add` writes `package.json`. An embedder derives it from the
    /// package manager of the project.
    pub add_convention: AddConvention,

    /// Whether a lockfile's registry.npmjs.org stands for the configured registry, and
    /// `replace-registry-host` is read: npm. pnpm 10 to 12 and Yarn 1 download from the
    /// address a lockfile records.
    pub replaces_registry_host: bool,

    /// The registries a pnpm project gives names to, pnpm's own (`gh`) included. A
    /// specifier such as `work:^1.0.0` asks one of them, and a lockfile says which of
    /// them gave a package. Empty, `<alias>:` has no meaning, which is right for every
    /// project that isn't pnpm's.
    pub named_registries: NamedRegistries,

    /// Whether npm's rules for the age of a release hold: `min-release-age` and `before`
    /// are read beside `minimumReleaseAge`, and only a version that is newly picked has
    /// to meet the limit, never one the lockfile has.
    pub npm_release_age: bool,

    /// What npm's `allow-git` and its siblings are where nobody sets them. `None` where
    /// they aren't read, which is every project that isn't npm's.
    pub npm_sources: Option<AllowedSources>,

    /// Replacement `packageExtensions` source. `Some(map)` makes the supplied
    /// map the manifest's *sole* packageExtensions contribution —
    /// `PackageJson::package_extensions` returns it verbatim instead of
    /// walking the manifest's `pnpm.packageExtensions` / `aube.packageExtensions`
    /// / top-level `packageExtensions` sources. `None` (default) leaves upstream
    /// behavior untouched (walk every source).
    ///
    /// The embedder seam for tools that scope which packageExtensions home
    /// applies per active PM — top-level `packageExtensions` is a nub-identity
    /// neutral field (no PM reads it except through a branded home), so nub
    /// honors it only under its own identity and drops it under an npm/pnpm/
    /// yarn/bun compat role. Same shape and contract as [`embedder_overrides`].
    ///
    /// [`embedder_overrides`]: Self::embedder_overrides
    pub embedder_package_extensions: Option<serde_json::Map<String, serde_json::Value>>,

    /// Whether the compatibility database of pnpm and Yarn extends a package before the
    /// project's own `packageExtensions` do. The first extension that names a dependency
    /// wins, so in their projects the database does. `false` (default): the project's own.
    pub database_extends_first: bool,

    /// The `packageExtensions` of the root's `package.json` in a project whose npm or Bun
    /// applies them, or `None` where the project's package manager doesn't read them
    /// there. Unlike every other source of them these are no repair that a lockfile leaves
    /// out: both tools record what they do to a package.
    pub manifest_extensions: Option<ManifestExtensions>,

    /// Whether the `npm ci` of the project adds the optional packages that the lockfile
    /// lacks, and so refuses that lockfile. npm 11.6.2 began that. `false` (default) where
    /// the project declares no npm, since an older one can be what it uses.
    pub npm_ci_adds_optionals: bool,

    pub pack_json: PackJson,

    pub rebuild_hooks: RebuildHooks,

    /// Bundled ecosystem `packageExtensions` defaults an embedder supplies,
    /// applied as the LOWEST-precedence layer on top of the user/project
    /// extensions and the vendored catalogs. Additive only — `apply_package_extensions` uses
    /// `extend_missing`, so a dependency a package already declares is never
    /// overwritten, and user extensions (parsed first in
    /// `resolve_dependency_policy`) win per-key over bundled ones.
    ///
    /// Deliberately SEPARATE from [`embedder_package_extensions`]: that seam
    /// is a *replacement* source that also feeds the lockfile
    /// `packageExtensionsChecksum` (via `effective_package_extensions`). Routing
    /// bundled defaults through it would make every bundled-list bump change
    /// the checksum, drift every existing lockfile, and abort
    /// `--frozen-lockfile` under `enforce_package_extensions_checksum`. This
    /// field is read ONLY by `resolve_dependency_policy`, never by the checksum
    /// path — so a bundled-list update is a no-op for existing lockfiles. Its
    /// optional peers are in no lockfile: every install links them, and an
    /// install by another release of the list links again.
    ///
    /// [`embedder_package_extensions`]: Self::embedder_package_extensions
    pub bundled_package_extensions: Option<BundledPackageExtensions>,

    /// Whether the embedder treats `packageExtensions` as a checksummed,
    /// drift-enforced config like pnpm does. `false` (default) preserves
    /// upstream behavior: aube stamps `packageExtensionsChecksum` only onto
    /// `pnpm-lock.yaml` (registry byte-parity with pnpm) and never validates
    /// it, so a packageExtensions edit never re-resolves or frozen-fails.
    ///
    /// When `true` (nub), the embedder additionally (1) stamps the checksum
    /// onto its own generic lockfile (the `Aube` kind = `nub.lock`, pnpm-v9
    /// bytes) so the drift check reaches a fixpoint, and (2) treats a
    /// stored-vs-computed checksum mismatch as lockfile drift — a normal
    /// install re-resolves, a `--frozen-lockfile` install aborts — mirroring
    /// pnpm's `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`. Harmless under lockfile
    /// kinds that carry no checksum (npm/yarn/bun): stored and computed both
    /// resolve to `None`, so the check is a no-op.
    pub enforce_package_extensions_checksum: bool,

    /// Replacement DEFAULT shell for every lifecycle-script spawn, used only
    /// when the user configured no `script-shell` (which still wins). `None`
    /// (default) keeps aube's platform default — `sh -c` on Unix, `cmd.exe
    /// /d /s /c` on Windows.
    ///
    /// Exists for the Windows default specifically: an embedder that runs the
    /// same POSIX script bodies through its own surfaces wants ONE shell, and
    /// a POSIX shell is the more robust choice under an OS sandbox because it
    /// needs no filesystem-ancestor repair to behave correctly. aube itself
    /// takes no position — it consumes whatever the embedder resolved.
    pub default_script_shell: Option<ScriptShell>,
}

/// [`EngineContext::manifest_extensions`].
#[derive(Clone, Debug)]
pub struct ManifestExtensions {
    pub dialect: ExtensionDialect,
    /// The field's value. Without one the lockfile still has to lose what earlier rules
    /// did.
    pub field: Option<serde_json::Value>,
    /// Whether the project asks for a version of its package manager that has the feature.
    /// If not, an older one can have written the lockfile and ignored the field.
    pub is_pinned: bool,
}

/// What `pack --json` prints for one package and for several.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackJson {
    /// The package, or a list of several, as in pnpm.
    OneOrList,
    /// A list, as in npm up to 11.
    List,
    /// An object with the packages by name, as in npm since 12.
    ByName,
}

/// The projects whose own scripts `rebuild` runs, after those of the packages. With the
/// name of a package it runs none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebuildHooks {
    /// With `--pending`, those whose scripts an install left out, as in pnpm 12.
    LeftOut,
    /// The one it runs in, or those that it is filtered to, as in pnpm up to 11.
    Covered,
    /// Every project of the workspace, as in npm, which leaves out the root since 12.
    Npm { with_root: bool },
}

/// Whose rules [`ManifestExtensions`] follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionDialect {
    /// npm from 12.0.0 on.
    Npm,
    /// Bun from 1.4.4 on.
    Bun,
}

/// A shell invocation: the program plus the leading args that precede the
/// script body. Two args are needed because a multi-call binary dispatches on
/// an applet name — busybox is spawned as `busybox.exe sh -c <body>`, where a
/// plain shell takes `<shell> -c <body>`.
#[derive(Clone, Debug)]
pub struct ScriptShell {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The shell is busybox-w32, so a body gets `aube_scripts::busybox_prologue`
    /// in front. Without it, `$npm_package_name` expands to nothing, because the
    /// shell up-cases every name it loads from the Windows environment.
    pub busybox: bool,
}

/// A release of pnpm: major, minor, patch.
pub type PnpmRelease = (u64, u64, u64);

/// What pnpm 10 and older read from the `pnpm` object in `package.json`, and never from
/// `.npmrc`.
pub const PNPM_MANIFEST_SETTINGS: &[&str] = &[
    "allowBuilds",
    "allowNonAppliedPatches",
    "allowUnusedPatches",
    "allowedDeprecatedVersions",
    "auditConfig",
    "configDependencies",
    "executionEnv",
    "ignorePatchFailures",
    "ignoredBuiltDependencies",
    "ignoredOptionalDependencies",
    "neverBuiltDependencies",
    "onlyBuiltDependencies",
    "onlyBuiltDependenciesFile",
    "overrides",
    "packageExtensions",
    "patchedDependencies",
    "peerDependencyRules",
    "requiredScripts",
    "supportedArchitectures",
    "updateConfig",
];

/// The first pnpm that takes the setting `name` from `pnpm-workspace.yaml`. The late ones
/// are settings that pnpm had worked out before it opened the file. pnpm 10 never stopped
/// doing that with `lockfile`.
// @lat: [[research/pnpm-settings-files#Where each pnpm reads a project's settings#Three files]]
pub fn pnpm_yaml_since(name: &str) -> PnpmRelease {
    match name {
        "catalog" | "catalogs" | "packages" => (0, 0, 0),
        "overrides" => (10, 5, 1),
        name if PNPM_MANIFEST_SETTINGS.contains(&name) => (10, 5, 0),
        "sharedWorkspaceLockfile" => (10, 8, 0),
        "sideEffectsCache" | "sideEffectsCacheReadonly" => (10, 8, 1),
        "gitBranchLockfile"
        | "mergeGitBranchLockfiles"
        | "mergeGitBranchLockfilesBranchPattern" => (10, 21, 0),
        "lockfile" => (11, 0, 0),
        _ => (10, 6, 0),
    }
}

/// The field a project's package manager reads overrides from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverridesHome {
    /// `overrides` in `package.json`: npm, Bun, and the engine's own projects.
    Overrides,
    /// `resolutions` in `package.json`: Yarn.
    Resolutions,
    /// `overrides` among pnpm's settings, in whichever file holds those.
    PnpmSettings,
}

impl Default for EngineContext {
    /// Upstream-neutral defaults — an unset context reproduces standalone aube
    /// behavior for every seam.
    fn default() -> Self {
        Self {
            embedder_overrides: None,
            overrides_home: OverridesHome::Overrides,
            trusted_dependencies_honored: true,
            runtime_downloads: None,
            read_branded_pnpm_config: true,
            pnpm_reads_manifest: true,
            plain_ranges: PlainRanges::Members,
            member_pick: MemberPick::Member,
            nameless_members: NamelessMembers::Kept,
            lockfile_place: None,
            checks_locked_versions: false,
            ci_freezes_preferred_lockfile: false,
            vendor_variables_mean_ci: false,
            checkout_settings: CheckoutSettings::None,
            read_pnpm_global_config: true,
            read_layout_from_workspace_yaml: true,
            read_pnpm_config_env_registry: false,
            npmrc_settings_allowlist: false,
            pnpm_only_settings: &[],
            npmrc_lossy_env: false,
            peer_hoisting: PeerHoisting::Pnpm11,
            legacy_peer_deps: false,
            npm_copies_folders: false,
            root_path_peers: RootPathPeers::Copy,
            weighs_versions: false,
            takes_deprecated_latest: false,
            tag_stand_in: TagStandIn::Pnpm,
            records_ssh_git_remote: true,
            pins_github_tag_ids: false,
            declared_pnpm: None,
            ignored_pnpmfile_keeps_checksum: true,
            pnpm_9_checksums: false,
            patches_record_path: true,
            global_pnpmfile_duplicate_hashed: true,
            lockfile_dir_moves_named_pnpmfiles: true,
            list_covers_workspace: true,
            frozen_accepts_local_drift: false,
            bun_compares_folders: true,
            pnpm_engines_verbatim: false,
            pnpm_records_empty_bundled_dependencies: false,
            pnpm_puts_dependencies_first: false,
            pnpm_yaml_writer: PnpmYamlWriter::Pnpm12,
            override_selections: &crate::overrides::OverrideSelection::ALL,
            npmrc_lists_verbatim: false,
            workspace_npmrc: WorkspaceNpmrc::RootBeneathMember,
            npmrc_home: crate::home::NpmrcHome::Npm,
            workspace_membership: WorkspaceMembership::EveryProject,
            pnpm_yaml_marks_workspaces: false,
            invocation_dir: None,
            read_yarn_config: false,
            yarn_is_classic: false,
            yarn_links_as_pnpm: false,
            read_bun_config: false,
            read_manifest_root_config: false,
            pnpmfile_default_enabled: true,
            synthetic_user_npmrc_entries: Vec::new(),
            synthetic_project_npmrc_entries: Vec::new(),
            synthetic_npmrc_wins: false,
            project_config_settings: Vec::new(),
            cli_supported_architectures: CliSupportedArchitectures::default(),
            path_prepends: Vec::new(),
            env_overlay: Vec::new(),
            dep_env: Vec::new(),
            jail_env: None,
            runtime_node_dir: None,
            runtime_node_bin: None,
            runtime_node_version: None,
            pending_node: None,
            lifecycle_user_agent_product: None,
            add_convention: AddConvention::default(),
            replaces_registry_host: false,
            named_registries: NamedRegistries::default(),
            npm_release_age: false,
            npm_sources: None,
            embedder_package_extensions: None,
            database_extends_first: false,
            manifest_extensions: None,
            npm_ci_adds_optionals: false,
            pack_json: PackJson::OneOrList,
            rebuild_hooks: RebuildHooks::LeftOut,
            bundled_package_extensions: None,
            enforce_package_extensions_checksum: false,
            default_script_shell: None,
        }
    }
}

impl EngineContext {
    /// Whether the project's pnpm can be `release` or a later one, which it can
    /// be where the project declares none.
    pub fn pnpm_reaches(&self, (major, minor, patch): (u64, u64, u64)) -> bool {
        let Some(declared) = &self.declared_pnpm else {
            return true;
        };
        aube_semver::Range::parse(&format!(">={major}.{minor}.{patch}"))
            .is_some_and(|from| declared.intersects(&from))
    }

    /// Whether a package is installed all the same where its patch doesn't fit. pnpm 9 and 10
    /// do that for a patch whose key names no version, and from 10.7.0 on the project can set
    /// it for each: `ignorePatchFailures`.
    pub fn is_patch_lenient(&self, names_version: bool, ignores_failures: Option<bool>) -> bool {
        let setting = ignores_failures.filter(|_| self.pnpm_reaches((10, 7, 0)));
        let is_older = self.pnpm_9_checksums || !self.pnpm_reaches((11, 0, 0));
        is_older && setting.unwrap_or(!names_version)
    }

    /// Whether the build of a package from one of the `namedRegistries` is approved
    /// as `tool@work:1.0.0` and by no name alone: pnpm 12's rule. A project that
    /// declares no pnpm keeps the older one.
    pub fn approves_builds_by_registry(&self) -> bool {
        self.declared_pnpm.is_some() && self.pnpm_reaches((12, 0, 0))
    }

    /// Whether Yarn 2 or later installs the project. A Yarn of unknown version counts.
    pub fn is_yarn_berry(&self) -> bool {
        self.read_yarn_config && !self.yarn_is_classic
    }

    /// Whether the project's pnpm has `addMissingPeerTypes`.
    pub fn adds_missing_peer_types(&self) -> bool {
        self.read_branded_pnpm_config && self.pnpm_reaches((12, 0, 0))
    }

    /// Whether the project's pnpm builds only what the list `onlyBuiltDependencies` has.
    /// pnpm 9 runs every build until there is such a list, and 10.26 brought `allowBuilds`.
    pub fn approves_builds_by_list(&self) -> bool {
        self.declared_pnpm.is_some()
            && self.pnpm_reaches((10, 0, 0))
            && !self.pnpm_reaches((10, 26, 0))
    }

    /// Whether the project's pnpm leaves out a dependency that its package also declares
    /// as an optional peer, provided or not. pnpm 11.28 and 12.7 stopped that.
    pub fn optional_peer_replaces_dependency(&self) -> bool {
        !self.pnpm_has_change((28, 0), (7, 0))
    }

    /// How the project's pnpm takes a path of the workspace's root in another project.
    pub fn pnpm_root_path_peers(&self) -> RootPathPeers {
        if self.pnpm_reaches((12, 0, 0)) {
            RootPathPeers::FolderVersion
        } else if self.pnpm_reaches((11, 18, 0)) {
            RootPathPeers::Version
        } else {
            RootPathPeers::Copy
        }
    }

    /// Which peers the project's pnpm compares before it hoists a version for an optional
    /// peer (`peersAcceptProvidedVersions`).
    pub fn candidate_peers(&self) -> CandidatePeers {
        if !self.pnpm_has_change((28, 1), (8, 0)) {
            CandidatePeers::Unchecked
        } else if self.pnpm_reaches((12, 15, 0)) {
            CandidatePeers::Declared
        } else {
            CandidatePeers::Needed
        }
    }

    /// Whether `--frozen-lockfile` takes an optional dependency that a `pnpm-lock.yaml`
    /// has no row for as one pnpm could not resolve, and installs without it. pnpm 11.28
    /// and 12.6 began that, and 12.30 refuses it again.
    pub fn frozen_skips_unresolved_optionals(&self) -> bool {
        self.pnpm_has_change((28, 0), (6, 0)) && !self.pnpm_reaches((12, 30, 0))
    }

    /// Whether an install holds a lockfile it takes as it is to `blockExoticSubdeps`.
    /// pnpm 11.29 and 12.23 began that.
    pub fn checks_locked_subdependencies(&self) -> bool {
        self.checks_locked_versions && self.pnpm_has_change((29, 0), (23, 0))
    }

    /// Whether the project's pnpm installs without an optional dependency when its trust
    /// policy refuses every version, as pnpm 12 does. One that a project or a local package
    /// declares (`own`) stops the install since 12.30.
    pub fn lacks_refused_optional(&self, own: bool) -> bool {
        self.pnpm_reaches((12, 0, 0)) && !(own && self.pnpm_reaches((12, 30, 0)))
    }

    /// Whether the project's pnpm also installs without an optional dependency that only
    /// requires what the trust policy refuses or the registry doesn't give, as it does since
    /// 12.9.
    pub fn lacks_what_needs_missing(&self) -> bool {
        self.pnpm_reaches((12, 9, 0))
    }

    /// Whether the project's pnpm stops where the request for an optional dependency fails.
    /// Since 11.11 it does if the lockfile has a version of it (`is_locked`), and since 12.30
    /// also if a project or a local package declares it (`is_own`), because a frozen install
    /// refuses a lockfile without that.
    pub fn stops_without_optional(&self, is_own: bool, is_locked: bool) -> bool {
        is_locked && self.pnpm_has_change((11, 0), (0, 0))
            || is_own && self.read_branded_pnpm_config && self.pnpm_reaches((12, 30, 0))
    }

    /// Whether a resolve of the project's pnpm goes on where the archive of an optional
    /// package can't be fetched, as it does since 12.0. A frozen install always does.
    pub fn resolves_without_archives(&self) -> bool {
        self.pnpm_reaches((12, 0, 0))
    }

    /// Whether the project's pnpm has a change that a release of 11 and one of 12 brought,
    /// each given by its minor and patch.
    pub fn pnpm_has_change(&self, in_11: (u64, u64), in_12: (u64, u64)) -> bool {
        let reaches = |major, (minor, patch)| self.pnpm_reaches((major, minor, patch));
        reaches(11, in_11) && (!reaches(12, (0, 0)) || reaches(12, in_12))
    }

    /// Whether the project's pnpm takes a deprecated version, `latest` included, only where
    /// a range admits no other.
    pub fn pnpm_passes_deprecated(&self) -> bool {
        self.pnpm_has_change((28, 0), (6, 0))
    }

    /// How the project's package manager reads the keys of its overrides.
    pub fn override_keys(&self) -> KeySyntax {
        let (empty_range, patterns) = match self.override_selections[0].ranges {
            RangeMatching::Nub => return KeySyntax::CURRENT,
            RangeMatching::Pnpm if self.pnpm_has_change((13, 0), (0, 0)) => {
                (EmptyRange::Admitting, self.pnpm_reaches((12, 17, 0)))
            }
            RangeMatching::Pnpm | RangeMatching::Npm => (EmptyRange::Absent, false),
            RangeMatching::Bun | RangeMatching::BunNames => (EmptyRange::Nothing, false),
        };
        KeySyntax {
            empty_range,
            patterns,
        }
    }
}

static ACTIVE: OnceLock<RwLock<Arc<EngineContext>>> = OnceLock::new();

fn active() -> &'static RwLock<Arc<EngineContext>> {
    ACTIVE.get_or_init(Default::default)
}

/// A snapshot of the active engine context, or [`EngineContext::default`] when
/// nothing was set. Shared rather than copied, because one command reads it
/// hundreds of times. Never panics.
pub fn engine_context() -> Arc<EngineContext> {
    match active().read() {
        Ok(guard) => Arc::clone(&guard),
        Err(poisoned) => Arc::clone(&poisoned.into_inner()),
    }
}

/// Replace the whole engine context. Use when an embedder computes every field
/// at once; prefer [`update_engine_context`] when populating fields across the
/// different phases of a run.
pub fn set_engine_context(context: impl Into<Arc<EngineContext>>) {
    let context = context.into();
    match active().write() {
        Ok(mut guard) => *guard = context,
        Err(poisoned) => *poisoned.into_inner() = context,
    }
}

/// Mutate the active engine context in place. The closure receives a mutable
/// reference to the current context (its prior fields preserved), so an
/// embedder can populate one field per phase without clobbering the others.
pub fn update_engine_context(f: impl FnOnce(&mut EngineContext)) {
    match active().write() {
        Ok(mut guard) => f(Arc::make_mut(&mut guard)),
        Err(poisoned) => f(Arc::make_mut(&mut poisoned.into_inner())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_reaches_the_newest_pnpm_it_admits() {
        for (declared, reaches) in [
            (None, true),
            (Some("12.14.0"), false),
            (Some("12.15.0"), true),
            (Some("^12.10.0"), true),
            (Some("~12.14.0"), false),
            (Some(">=12.12.0 <12.15.0"), false),
            (Some("11 || 12"), true),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            assert_eq!(context.pnpm_reaches((12, 15, 0)), reaches, "{declared:?}");
        }
    }

    #[test]
    fn pnpm_10_took_settings_from_the_workspace_file_one_group_at_a_time() {
        let names = [
            "catalogs",
            "supportedArchitectures",
            "overrides",
            "autoInstallPeers",
            "sharedWorkspaceLockfile",
            "sideEffectsCache",
            "gitBranchLockfile",
            "lockfile",
        ];
        for (release, read) in [
            ((9, 15, 9), 1),
            ((10, 5, 0), 2),
            ((10, 5, 2), 3),
            ((10, 6, 0), 4),
            ((10, 8, 0), 5),
            ((10, 20, 0), 6),
            ((10, 34, 10), 7),
            ((11, 0, 0), 8),
        ] {
            let mut names = names.to_vec();
            names.retain(|name| release >= pnpm_yaml_since(name));
            assert_eq!(names.len(), read, "pnpm {release:?} reads {names:?}");
        }
    }

    #[test]
    fn a_patch_that_does_not_fit_stops_an_install_as_in_the_projects_pnpm() {
        // The key names no version or one, each without `ignorePatchFailures`, with
        // `false`, and with `true`.
        let by_key = "yes yes yes | no no no";
        let by_setting = "yes no yes | no no yes";
        let never = "no no no | no no no";
        for (declared, pnpm_9_checksums, expected) in [
            (None, false, never),
            (None, true, by_setting),
            (Some("9.15.9"), true, by_key),
            (Some("10.6.5"), false, by_key),
            (Some("10.7.0"), false, by_setting),
            (Some("10.34.10"), false, by_setting),
            (Some(">=10"), false, never),
            (Some("11.0.0"), false, never),
            (Some("12.30.1"), false, never),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                pnpm_9_checksums,
                ..EngineContext::default()
            };
            let answers = [false, true].map(|names_version| {
                [None, Some(false), Some(true)].map(|setting| {
                    let goes_on = context.is_patch_lenient(names_version, setting);
                    if goes_on { "yes" } else { "no" }
                })
            });
            let answers = answers.map(|it| it.join(" ")).join(" | ");
            assert_eq!(answers, expected, "{declared:?}, {pnpm_9_checksums}");
        }
    }

    #[test]
    fn an_optional_peer_replaces_a_dependency_up_to_pnpm_11_27_and_12_6() {
        for (declared, replaces) in [
            (None, false),
            (Some("10.34.10"), true),
            (Some("11.27.1"), true),
            (Some("11.28.0"), false),
            (Some("12.0.0"), true),
            (Some("12.6.4"), true),
            (Some("12.7.0"), false),
            (Some("^12.0.0"), false),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            let answer = context.optional_peer_replaces_dependency();
            assert_eq!(answer, replaces, "{declared:?}");
        }
    }

    #[test]
    fn a_path_of_the_root_counts_by_its_version_from_pnpm_11_18() {
        use RootPathPeers::{Copy, FolderVersion, Version};
        for (declared, rule) in [
            (None, FolderVersion),
            (Some("9.15.9"), Copy),
            (Some("10.34.10"), Copy),
            (Some("11.17.0"), Copy),
            (Some("11.18.0"), Version),
            (Some("^11.0.0"), Version),
            (Some("12.0.0"), FolderVersion),
            (Some(">=11.0.0"), FolderVersion),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            assert_eq!(context.pnpm_root_path_peers(), rule, "{declared:?}");
        }
    }

    #[test]
    fn a_hoisted_versions_own_peers_count_from_pnpm_11_28_1_and_12_8_on() {
        use CandidatePeers::{Declared, Needed, Unchecked};
        for (declared, counted) in [
            (None, Declared),
            (Some("10.34.10"), Unchecked),
            (Some("11.28.0"), Unchecked),
            (Some("11.28.1"), Needed),
            (Some("12.7.0"), Unchecked),
            (Some("12.8.0"), Needed),
            (Some("12.14.0"), Needed),
            (Some("12.15.0"), Declared),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            assert_eq!(context.candidate_peers(), counted, "{declared:?}");
        }
    }

    #[test]
    fn unresolved_optionals_are_skipped_by_the_pnpm_releases_that_do() {
        for (declared, skips) in [
            (None, false),
            (Some("10.34.10"), false),
            (Some("11.27.1"), false),
            (Some("11.28.0"), true),
            (Some("^11.0.0"), true),
            (Some("12.5.1"), false),
            (Some("12.6.0"), true),
            (Some("~12.6.0"), true),
            (Some(">=12.6.0 <12.30.0"), true),
            (Some("~12.5.0"), false),
            (Some("12.30.0"), false),
            (Some("^12.6.0"), false),
            (Some("13.0.0"), false),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            let answer = context.frozen_skips_unresolved_optionals();
            assert_eq!(answer, skips, "{declared:?}");
        }
    }

    #[test]
    fn what_the_trust_policy_refuses_is_left_out_by_the_pnpm_releases_that_do() {
        for (declared, of_package, own, above) in [
            (None, true, false, true),
            (Some("11.29.1"), false, false, false),
            (Some("12.0.0"), true, true, false),
            (Some("12.8.2"), true, true, false),
            (Some("12.9.0"), true, true, true),
            (Some("12.29.0"), true, true, true),
            (Some("12.30.0"), true, false, true),
            (Some("^12.0.0"), true, false, true),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                ..EngineContext::default()
            };
            let answer = (
                context.lacks_refused_optional(false),
                context.lacks_refused_optional(true),
                context.lacks_what_needs_missing(),
            );
            assert_eq!(answer, (of_package, own, above), "{declared:?}");
        }
    }

    #[test]
    fn an_optional_dependency_that_cannot_be_fetched_stops_the_pnpm_releases_that_it_does() {
        for (declared, reads_pnpm_config, own, locked, archive) in [
            (None, true, true, true, false),
            // A project of Nub's own.
            (None, false, false, true, false),
            (Some("10.34.10"), true, false, false, true),
            (Some("11.10.0"), true, false, false, true),
            (Some("11.11.0"), true, false, true, true),
            (Some("12.0.0"), true, false, true, false),
            (Some("12.29.0"), true, false, true, false),
            (Some("12.30.0"), true, true, true, false),
        ] {
            let context = EngineContext {
                declared_pnpm: declared.and_then(aube_semver::Range::parse),
                read_branded_pnpm_config: reads_pnpm_config,
                ..EngineContext::default()
            };
            let answer = (
                context.stops_without_optional(true, false),
                context.stops_without_optional(false, true),
                !context.resolves_without_archives(),
            );
            assert_eq!(answer, (own, locked, archive), "{declared:?}");
            assert!(!context.stops_without_optional(false, false));
        }
    }

    /// With nothing set, every field is upstream-neutral. This is the
    /// behavior-neutrality contract: an embedder that sets nothing gets aube.
    /// (Mirrors `identity::tests::embedder_unset_is_aube`.)
    #[test]
    fn default_is_upstream_neutral() {
        let ctx = EngineContext::default();
        assert_eq!(ctx.embedder_overrides, None);
        assert!(ctx.trusted_dependencies_honored);
        assert!(ctx.read_branded_pnpm_config);
        assert!(ctx.read_pnpm_global_config);
        assert!(!ctx.read_pnpm_config_env_registry);
        assert!(!ctx.read_yarn_config);
        assert!(!ctx.yarn_is_classic);
        assert!(!ctx.read_bun_config);
        assert!(!ctx.read_manifest_root_config);
        assert!(ctx.pnpmfile_default_enabled);
        assert!(ctx.pnpm_reads_manifest);
        assert!(ctx.synthetic_user_npmrc_entries.is_empty());
        assert!(ctx.synthetic_project_npmrc_entries.is_empty());
        assert!(ctx.project_config_settings.is_empty());
        assert!(ctx.path_prepends.is_empty());
        assert!(ctx.env_overlay.is_empty());
        assert!(ctx.dep_env.is_empty());
        assert_eq!(ctx.runtime_node_dir, None);
        assert_eq!(ctx.runtime_node_bin, None);
        assert_eq!(ctx.runtime_node_version, None);
        assert_eq!(ctx.pending_node, None);
        assert_eq!(ctx.lifecycle_user_agent_product, None);
        assert_eq!(ctx.add_convention, AddConvention::Pnpm);
        assert!(ctx.named_registries.is_empty());
        assert_eq!(ctx.embedder_package_extensions, None);
        assert!(ctx.bundled_package_extensions.is_none());
        assert!(!ctx.enforce_package_extensions_checksum);
    }
}
