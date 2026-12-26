use super::{DepSelection, FrozenMode, FrozenOverride, GlobalVirtualStoreFlags};

#[derive(Debug, usage_rs::Args)]
pub struct InstallArgs {
    /// Install only devDependencies. `--prod` wins over it, as in pnpm.
    #[usage(short = 'D', long)]
    pub dev: bool,
    /// Skip devDependencies; install only production deps.
    #[usage(short = 'P', long, long = "production")]
    pub prod: bool,
    /// Allow every dependency's lifecycle scripts to run.
    ///
    /// Bypasses the `allowBuilds` allowlist. Do not use in CI.
    #[usage(long)]
    pub dangerously_allow_all_builds: bool,
    /// Resolve and report what would happen without writing the lockfile
    /// or linking node_modules.
    #[usage(long, conflicts = "--lockfile-only")]
    pub dry_run: bool,
    /// Re-resolve lockfile entries whose spec drifted from package.json.
    ///
    /// Leaves everything else pinned at its locked version. Unchanged
    /// specs keep their existing version and integrity hash; only
    /// drifted entries (and any new transitives they pull in) get
    /// re-resolved.
    #[usage(
        long,
        conflicts(
            "--frozen-lockfile",
            "--no-frozen-lockfile",
            "--prefer-frozen-lockfile"
        )
    )]
    pub fix_lockfile: bool,
    /// Force reinstall, ignoring lockfile/state freshness.
    ///
    /// Bypasses the `node_modules/.aube-state` freshness check and
    /// resolves again even when nothing has drifted, keeping the versions
    /// the lockfile has. Mirrors pnpm's `install --force`.
    #[usage(long)]
    pub force: bool,
    /// Add a global pnpmfile that runs before the local one.
    ///
    /// Mirrors pnpm's `--global-pnpmfile <path>`. Relative paths
    /// resolve against the project root. The global hook runs first
    /// and the local hook (if any) runs second, so local mutations
    /// win on conflicts — matching pnpm's composition order.
    #[usage(long, value_name = "PATH")]
    pub global_pnpmfile: Option<std::path::PathBuf>,
    /// Run no pnpmfile for this install, overriding `ignorePnpmfile`.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_pnpmfile: Option<bool>,
    /// Skip all lifecycle scripts, the project's own and its dependencies'.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Resolve dependencies and write the lockfile, but don't link
    /// `node_modules`.
    ///
    /// Useful for CI workflows that only update the lockfile.
    #[usage(long, conflicts = "--frozen-lockfile")]
    pub lockfile_only: bool,
    /// Merge per-branch lockfiles into the main `aube-lock.yaml`.
    ///
    /// Combines every `aube-lock.<branch>.yaml` file in the project
    /// into `aube-lock.yaml` and deletes the branch files. Companion
    /// to `gitBranchLockfile`. When
    /// `mergeGitBranchLockfilesBranchPattern` is set in
    /// `pnpm-workspace.yaml`, this happens automatically on matching
    /// branches; the flag forces it regardless.
    #[usage(long)]
    pub merge_git_branch_lockfiles: bool,
    /// Set the starting concurrency for registry requests.
    ///
    /// Overrides `network-concurrency` from `.npmrc` /
    /// `aube-workspace.yaml` when set. Seeds aube's adaptive limiter
    /// rather than capping it: concurrency still grows and shrinks in
    /// response to registry throttling. Falls back to an auto-scaled
    /// default of worker count x3, clamped to 16-128.
    #[usage(long, value_name = "N")]
    pub network_concurrency: Option<u64>,
    /// Skip optionalDependencies; don't install optional native modules.
    #[usage(long)]
    pub no_optional: bool,
    /// Inverse of `--side-effects-cache`.
    #[usage(long, overrides = "--side-effects-cache")]
    pub no_side_effects_cache: bool,
    /// Inverse of `--verify-store-integrity`.
    ///
    /// Skips the SHA-512 verify step for every tarball aube pulls
    /// into the store during this install.
    #[usage(long, overrides = "--verify-store-integrity")]
    pub no_verify_store_integrity: bool,
    /// Which layout to materialize `node_modules/` as.
    ///
    /// `isolated` (default) uses pnpm's `.aube/`-backed symlink tree;
    /// `hoisted` builds an npm-style flat tree with conflict nesting.
    /// Overrides `node-linker` / `nodeLinker` from `.npmrc` /
    /// `aube-workspace.yaml` when set. `pnp` is not supported.
    #[usage(long, value_name = "MODE")]
    pub node_linker: Option<String>,
    /// How to import package files from the global store into the
    /// virtual store.
    ///
    /// One of `auto` (default: detect the fastest strategy),
    /// `hardlink`, `copy`, `clone` (reflink; falls back to copy), or
    /// `clone-or-copy` (reflink with a copy fallback). Overrides
    /// `package-import-method` /
    /// `packageImportMethod` from `.npmrc` / `aube-workspace.yaml`
    /// when set.
    #[usage(long, value_name = "METHOD")]
    pub package_import_method: Option<String>,
    /// Override the local pnpmfile location.
    ///
    /// Mirrors pnpm's `--pnpmfile <path>`. Relative paths resolve
    /// against the project root; absolute paths are used as-is. Wins
    /// over the `pnpmfile` setting. A missing file fails the command.
    #[usage(long, value_name = "PATH")]
    pub pnpmfile: Option<std::path::PathBuf>,
    /// Selectively hoist matching transitive deps to the root node_modules.
    ///
    /// Repeatable; comma-separated values are also accepted.
    #[usage(long, value_name = "GLOB", delimiter = ',')]
    pub public_hoist_pattern: Vec<String>,
    /// How to resolve version ranges.
    ///
    /// `highest` (pnpm's classic behavior) or `time-based` (pick the
    /// lowest satisfying direct dep and constrain transitives by a
    /// publish-date cutoff). Accepts pnpm's aliases `time` and
    /// `lowest-direct`. When omitted, falls back to the
    /// `resolution-mode` key in `.npmrc` / `aube-workspace.yaml`.
    #[usage(long, value_name = "MODE")]
    pub resolution_mode: Option<String>,
    /// Hoist every non-local transitive dep to the top-level
    /// `node_modules/`.
    ///
    /// Overrides `shamefully-hoist` / `shamefullyHoist` from
    /// `.npmrc` / `aube-workspace.yaml` when set.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub shamefully_hoist: Option<bool>,
    /// Cache post-build side effects for dependency packages.
    ///
    /// Defaults to on and only applies to packages allowed by
    /// `allowBuilds` / `onlyBuiltDependencies`. Pair with
    /// `--no-side-effects-cache` to opt out.
    #[usage(long, overrides = "--no-side-effects-cache")]
    pub side_effects_cache: bool,
    /// Verify tarball SHA-512 before importing into the store.
    ///
    /// Checks each tarball against the lockfile integrity. Defaults to
    /// `true` (pnpm parity); pair with `--no-verify-store-integrity`
    /// to skip.
    #[usage(long, overrides = "--no-verify-store-integrity")]
    pub verify_store_integrity: bool,
    /// Short alias for the global `--workspace-root` flag.
    ///
    /// Runs install from the workspace root regardless of cwd (`pnpm
    /// install -w`).
    #[usage(short = 'w', hide)]
    pub workspace_root_short: bool,
    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::LockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

impl InstallArgs {
    /// Build the CLI flag bag that feeds
    /// [`aube_settings::ResolveCtx::cli`]. Each entry is a
    /// `(flag_name, value)` pair where `flag_name` matches a
    /// `sources.cli` alias declared in `settings.toml`. Values are
    /// already normalized to the raw form the
    /// `aube_settings::values::*_from_cli` helpers expect
    /// (`"true"`/`"false"` for bools, passthrough for strings). Only
    /// flags explicitly present on the command line are emitted —
    /// unset flags stay out of the bag so they don't override
    /// lower-precedence sources with their clap-derived default.
    pub fn to_cli_flag_bag(
        &self,
        global: Option<FrozenOverride>,
        global_gvs: GlobalVirtualStoreFlags,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        if let Some(mode) = self.resolution_mode.as_deref() {
            out.push(("resolution-mode".to_string(), mode.to_string()));
        }
        if let Some(linker) = self.node_linker.as_deref() {
            out.push(("node-linker".to_string(), linker.to_string()));
        }
        if let Some(method) = self.package_import_method.as_deref() {
            out.push(("package-import-method".to_string(), method.to_string()));
        }
        for pattern in &self.public_hoist_pattern {
            out.push(("public-hoist-pattern".to_string(), pattern.to_string()));
        }
        if let Some(hoists) = self.shamefully_hoist {
            out.push(("shamefully-hoist".to_string(), hoists.to_string()));
        }
        out.extend(global_gvs.to_cli_flag_bag());
        if let Some(ovr) = global {
            let (k, v) = ovr.cli_flag_bag_entry();
            out.push((k.to_string(), v.to_string()));
        }
        if let Some(n) = self.network_concurrency {
            out.push(("network-concurrency".to_string(), n.to_string()));
        }
        if self.verify_store_integrity {
            out.push(("verify-store-integrity".to_string(), "true".to_string()));
        }
        if self.no_verify_store_integrity {
            out.push(("verify-store-integrity".to_string(), "false".to_string()));
        }
        if self.side_effects_cache {
            out.push(("side-effects-cache".to_string(), "true".to_string()));
        }
        if self.no_side_effects_cache {
            out.push(("side-effects-cache".to_string(), "false".to_string()));
        }
        if self.dangerously_allow_all_builds {
            out.push((
                "dangerously-allow-all-builds".to_string(),
                "true".to_string(),
            ));
        }
        out.extend(crate::commands::ignore_scripts_flag(self.ignore_scripts));
        // `--fix-lockfile` is a distinct `FrozenMode::Fix` state, not a
        // `frozen-lockfile=false` shorthand — don't leak it into the
        // settings bag; `into_options` routes it directly.
        out
    }

    /// Resolve this CLI arg set into a full `InstallOptions`,
    /// taking the mode the settings have `configured`
    /// ([`FrozenOverride::configured`]) when no CLI flag forces it. Takes
    /// a pre-built `cli_flags` bag so the caller can reuse a single
    /// `to_cli_flag_bag` call for both the early `ResolveCtx` (used to
    /// read those settings) and the `InstallOptions.cli_flags` field
    /// that threads the same values into `install::run`.
    pub fn into_options(
        self,
        global: Option<FrozenOverride>,
        configured: Option<FrozenOverride>,
        cli_flags: Vec<(String, String)>,
        env_snapshot: Vec<(String, String)>,
    ) -> InstallOptions {
        let force = self.force;
        let chosen = FrozenOverride::chosen(global, configured);
        let frozen = chosen == Some(FrozenOverride::Frozen);
        // `--force` without an explicit frozen mode re-resolves. In a pnpm project the
        // lockfile that CI freezes stays frozen, as in pnpm.
        let ci_holds = aube_util::engine_context().read_branded_pnpm_config;
        let mode = match FrozenMode::from_override(chosen, self.lockfile_only) {
            _ if self.fix_lockfile => FrozenMode::Fix,
            FrozenMode::Frozen if frozen || ci_holds => FrozenMode::Frozen,
            _ if force && global.is_none() => FrozenMode::No,
            mode => mode,
        };
        // pnpm parity: `--frozen-lockfile` and its setting error on a missing
        // lockfile (ERR_PNPM_NO_LOCKFILE), but the auto-CI default does
        // not — CI without a lockfile just does a regular resolve + write.
        let strict_no_lockfile = mode == FrozenMode::Frozen && frozen;
        InstallOptions {
            project_dir: None,
            register_in_store: true,
            mode,
            dep_selection: DepSelection::from_flags(self.prod, self.dev, self.no_optional),
            ignore_pnpmfile: self.ignore_pnpmfile,
            pnpmfile: self.pnpmfile,
            global_pnpmfile: self.global_pnpmfile,
            picks: Default::default(),
            placements: Default::default(),
            picks_anew: false,
            stays_in_project: false,
            clean: false,
            pre_resolution_hook_already_ran: false,
            root_preinstall_already_ran: false,
            dry_run: self.dry_run,
            lockfile_only: self.lockfile_only,
            rewrite_lockfile: self.fix_lockfile,
            merge_git_branch_lockfiles: self.merge_git_branch_lockfiles,
            dangerously_allow_all_builds: self.dangerously_allow_all_builds,
            network_mode: self.cache.mode(),
            minimum_release_age_override: None,
            revalidate_release_policy: false,
            locked_versions_checked: false,
            strict_no_lockfile,
            force,
            cli_flags,
            env_snapshot,
            git_prepare_depth: 0,
            inherited_build_policy: None,
            source_scripts: None,
            build_policy_override: None,
            workspace_filter: aube_workspace::selector::EffectiveFilter::default(),
            // Argumentless `aube install` runs root lifecycle hooks; the
            // chained-call constructor (`with_mode`) is where commands
            // with package args opt into skipping them.
            skip_root_lifecycle: false,
            lifecycle_importers: None,
            project_stages: ProjectStages::Install,
            run_dev_preinstall: true,
            script_command: "install",
            peer_check: PeerCheck::Every,
            // Argumentless `aube install` doesn't force the live-API
            // transitive gate by itself. `install::run` still runs
            // the gate when it detects fresh resolution (no
            // pre-existing lockfile, or the resolver picked a
            // version the lockfile didn't pin), and the
            // `advisoryCheckEveryInstall` setting flips it on for
            // every install — neither needs the caller to opt in.
            osv_transitive_check: false,
            control: super::InstallControl::default(),
            embedder_runtime: None,
        }
    }
}

/// Host-owned setting overrides for one embedded install.
///
/// The materialization toggle is injected at explicit-command precedence.
/// Storage paths remain native `PathBuf`s in an invocation task-local so Unix
/// paths do not lose filesystem identity. Standalone CLI commands leave this
/// empty.
#[derive(Debug, Clone, Default)]
pub struct EmbedderInstallOverrides {
    /// Use aube's shared global virtual store. `Some(false)` materializes
    /// packages inside the project so the host owns their complete lifecycle.
    pub use_global_virtual_store: Option<bool>,
    /// Directory for regenerable metadata caches.
    pub cache_dir: Option<std::path::PathBuf>,
    /// Root of the content-addressable package store.
    pub store_dir: Option<std::path::PathBuf>,
}

impl EmbedderInstallOverrides {
    pub(crate) fn append_to(&self, settings: &mut Vec<(String, String)>) {
        if let Some(enabled) = self.use_global_virtual_store {
            settings.push(("enableGlobalVirtualStore".to_string(), enabled.to_string()));
        }
    }
}

/// Aggregated options for `install::run`. Grouped into a struct so we can add
/// more flags (`--no-optional`, `--offline`, etc.) without changing every caller.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Explicit project directory for in-process nested installs. When
    /// unset, install discovers the project from the logical command cwd.
    pub project_dir: Option<std::path::PathBuf>,
    /// Whether this install records its project in the store's registry, so
    /// `store prune` can see what the project still needs. Default true.
    ///
    /// `dlx` / `nubx` / `create` install into a scratch directory they delete
    /// on exit, so a record from one names a path that is already gone by the
    /// time anything reads it. Hygiene rather than correctness — the sweep
    /// drops such a record from the mark set and carries on — but each one
    /// costs a report line per prune until it ages out.
    pub register_in_store: bool,
    pub mode: FrozenMode,
    /// `--fix-lockfile`: write the lockfile even when the resolved graph matches
    /// the file on disk. Separate from [`FrozenMode::Fix`], which `add` and
    /// `remove` also use and which keeps the no-churn guard.
    pub rewrite_lockfile: bool,
    /// Which dep sections to keep in the materialized graph
    /// (`--prod` / `--dev` / `--no-optional`, in any valid combo).
    pub dep_selection: DepSelection,
    /// `--ignore-pnpmfile`: don't load or execute `.pnpmfile.mjs` / `.pnpmfile.cjs`
    /// hooks for this install, even if one exists in the project root.
    pub ignore_pnpmfile: Option<bool>,
    /// `--pnpmfile <path>`: override the local pnpmfile location for
    /// this run. Wins over the `pnpmfile` setting and the
    /// `.pnpmfile.mjs` / `.pnpmfile.cjs` defaults. `None` falls back to
    /// the setting, then the default search.
    pub pnpmfile: Option<std::path::PathBuf>,
    /// `--global-pnpmfile <path>`: add a second pnpmfile that runs
    /// *before* the local one, so org-wide rules can be layered under
    /// per-project hooks.
    pub global_pnpmfile: Option<std::path::PathBuf>,
    /// What `add` picked for each direct dependency it saved. The range it saved may
    /// admit others.
    pub picks: aube_resolver::Picks,
    /// Where `add` saved those, by project and name. An npm project saves the range again if a
    /// peer brings about another version.
    pub placements: crate::commands::add::Placements,
    /// Set by an `add` that has a version from somewhere else than the range it was given: a
    /// tag, no range at all, or no registry. pnpm then resolves even where the lockfile has
    /// what the project asks for now.
    pub picks_anew: bool,
    /// Set by a `prune`. If the packages are in the project, as after `nub ci`, they stay
    /// there, unless a setting says otherwise. In the store that projects share, everything
    /// would be linked anew.
    pub stays_in_project: bool,
    /// Set by `ci`: install as into a fresh checkout. See [`super::old_tree::OldTree`].
    pub clean: bool,
    /// Set by a command that already ran `preResolution` itself and is
    /// now chaining an install to materialize what it resolved — today
    /// only `aube update`. pnpm fires the hook once per install
    /// operation (one `mutateModules` call), so without this a single
    /// `update` would run the user's hook twice. Not a CLI flag: no
    /// user invocation sets it, and an ordinary `aube install` leaves
    /// it false and runs the hook itself.
    pub pre_resolution_hook_already_ran: bool,
    /// Set by a command that already ran the root project's `preinstall`
    /// before its own resolution and is chaining an install — today only
    /// an argumentless `aube update`, which runs it before the lockfile
    /// changes, as pnpm does. The chained install then skips it.
    pub root_preinstall_already_ran: bool,
    /// `--dry-run`: resolve dependencies and report the planned lockfile
    /// shape without writing lockfiles, node_modules, install state, or
    /// lifecycle outputs.
    pub dry_run: bool,
    /// `--lockfile-only`: resolve and write the lockfile, but skip
    /// linking `node_modules` and running lifecycle scripts. Useful
    /// for CI workflows that only need to refresh the lockfile.
    pub lockfile_only: bool,
    /// `--merge-git-branch-lockfiles`: force a one-shot branch
    /// lockfile merge before the main install runs. See
    /// [`aube_lockfile::merge_branch_lockfiles`]. Equivalent to the
    /// `mergeGitBranchLockfilesBranchPattern` setting matching the
    /// current branch.
    pub merge_git_branch_lockfiles: bool,
    /// `--dangerously-allow-all-builds`: run every dependency's
    /// lifecycle scripts, bypassing the `allowBuilds` allowlist.
    /// Equivalent to pnpm's `--dangerously-allow-all-builds`.
    pub dangerously_allow_all_builds: bool,
    /// `--offline` / `--prefer-offline`: controls whether the registry client
    /// is allowed to hit the network during resolve and fetch.
    pub network_mode: aube_registry::NetworkMode,
    /// CLI override for `minimumReleaseAge` in minutes. `None` means
    /// "consult .npmrc / workspace config" — the run path resolves it
    /// to a concrete value (defaulting to 1440) before creating the
    /// resolver. There is no CLI flag yet, so this is always `None`
    /// today; reserved so future flags don't change the call site.
    pub minimum_release_age_override: Option<u64>,
    /// Re-run resolution under an active `minimumReleaseAge` policy whenever a
    /// prefer-frozen install has already missed the no-op warm shortcut. This
    /// validates existing lockfile picks after resolved-settings drift while
    /// leaving unchanged warm installs and explicit frozen installs untouched.
    /// Default `false` preserves standalone aube behavior; embedders opt in.
    pub revalidate_release_policy: bool,
    /// The command has checked the age of every version that its change leaves
    /// in the lockfile, so this install doesn't.
    pub locked_versions_checked: bool,
    /// Error out if no lockfile is present. Matches pnpm's
    /// `ERR_PNPM_NO_LOCKFILE`: set by an explicit `--frozen-lockfile`
    /// flag and by `aube ci` / `aube clean-install`. The auto-CI
    /// default (`CI=1`, no explicit flag) leaves this `false` so a
    /// fresh checkout still resolves and writes a lockfile.
    pub strict_no_lockfile: bool,
    /// `--force`: re-resolve and relink even when `node_modules/.aube-state` says the
    /// tree is up to date. Mirrors pnpm's `install --force`.
    pub force: bool,
    /// Parsed CLI flag bag forwarded into
    /// [`aube_settings::ResolveCtx::cli`] so the build-time-generated
    /// `aube_settings::resolved::*` accessors can see CLI values with
    /// the highest precedence. Entries are `(long_flag, value)` pairs
    /// where `value` is already normalized to the raw form the
    /// type-specific resolver expects (`"true"`/`"false"` for bools,
    /// passthrough for strings). Populated at the clap-aware entry
    /// point via [`InstallArgs::to_cli_flag_bag`] and then threaded
    /// through every downstream caller that builds a `ResolveCtx`.
    pub cli_flags: Vec<(String, String)>,
    /// Process environment snapshot forwarded into
    /// [`aube_settings::ResolveCtx::env`]. Captured once at the
    /// clap-aware entry point via
    /// [`aube_settings::values::capture_env`] and threaded through so
    /// every `ResolveCtx` within a single `aube install` invocation
    /// sees the same env, keeping `preferFrozenLockfile` and the
    /// settings resolved inside [`run`] consistent. Commands that
    /// construct `InstallOptions` directly (`ci`, `deploy`) populate
    /// this with [`capture_env`] at their own entry point.
    pub env_snapshot: Vec<(String, String)>,
    /// Current git dependency prepare nesting depth. Kept in options so
    /// in-process prepare installs do not need cascading environment vars.
    pub git_prepare_depth: u32,
    /// Dependency build policy inherited by an in-process nested install.
    /// Used for git dependency `prepare`: the nested install runs in a
    /// scratch clone, but dependency build approval belongs to the outer
    /// project that requested the git package.
    pub inherited_build_policy: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    /// Whether the scripts that make a dependency's files run, for a caller
    /// that leaves the others to a later step: a git dependency's `prepare`,
    /// and the generator of a Yarn `exec:` one, which every install runs again.
    /// `None` follows `ignoreScripts`.
    pub source_scripts: Option<bool>,
    /// Fully replace the build policy discovered from manifests and
    /// workspace config. Used by throwaway installs whose trust boundary
    /// must not inherit ambient project/user approvals.
    pub build_policy_override: Option<std::sync::Arc<aube_scripts::BuildPolicy>>,
    /// Global `--filter` / `--filter-prod` selectors. Resolution and
    /// lockfile writing still happen at the workspace root; these
    /// selectors narrow only the graph passed to the linker. Prod-only
    /// selectors additionally skip `devDependencies` edges during
    /// graph traversal — see `aube_workspace::selector::EffectiveFilter`.
    pub workspace_filter: aube_workspace::selector::EffectiveFilter,
    /// Skip the projects' own lifecycle hooks (`preinstall` through
    /// `postprepare`). pnpm parity: those hooks fire only when the command
    /// is an install of everything — argumentless `pnpm install`, or an
    /// argumentless `pnpm update`. Every other user-facing entry point —
    /// `add`, `remove`, `dedupe`, `dlx`, patch tooling, the
    /// `ensure_installed` auto-install before `run`/`test` — must skip
    /// them so a chained `aube add foo` doesn't re-run an expensive root
    /// postinstall on every invocation. Independent of `ignoreScripts`,
    /// which also skips dep scripts. `with_mode()` defaults to `true`
    /// (chained-call constructor). The exceptions are argumentless
    /// `aube install` (`InstallArgs::into_options`), argumentless
    /// `aube update`, `aube dedupe`, `aube ci` / `aube deploy` (literal struct
    /// constructions), and the nested git-prepare install — that one's
    /// "root" IS the git dep itself and running its `prepare` is the
    /// whole point.
    pub skip_root_lifecycle: bool,
    /// Narrow the projects whose own lifecycle hooks run to these importer
    /// keys (`.` is the root). `None` runs them for the root and every
    /// member the install links, or for the root and the `--filter`
    /// selection. A non-recursive `update` in a workspace root is the
    /// caller that needs it: pnpm runs only the root's hooks there.
    pub lifecycle_importers: Option<std::collections::BTreeSet<String>>,
    /// Which stages the projects' own hooks run ([`ProjectStages`]).
    pub project_stages: ProjectStages,
    /// Run the root-only `pnpm:devPreinstall` hook before resolution.
    /// Unlike ordinary root lifecycle hooks, pnpm also runs this for
    /// `add` and `update`; other chained install callers leave it disabled.
    pub run_dev_preinstall: bool,
    /// Top-level package-manager command exposed to lifecycle scripts as
    /// `npm_command`. Chained callers override the install default so hooks
    /// can distinguish `add` and `update`.
    pub script_command: &'static str,
    pub peer_check: PeerCheck,
    /// Run the post-resolve transitive OSV `MAL-*` gate against
    /// the live OSV API (not the mirror). Flipped on by commands
    /// whose whole point is fresh resolution — `aube add` and
    /// `aube update` — so the freshest signal lands at the moment
    /// the user is changing what's installed. Default `false` for
    /// every other entry point; `install::run` also flips it on
    /// internally when `advisoryCheckEveryInstall` is set, when
    /// no lockfile existed before resolve, or when the resolver
    /// picked a `(name, version)` pair the lockfile didn't
    /// already pin.
    pub osv_transitive_check: bool,
    /// Invocation-scoped output, progress reporting, and cooperative
    /// cancellation. Standalone CLI callers use the default human output;
    /// embedders can select structured events or silence independently for
    /// each concurrent install.
    pub control: super::InstallControl,
    /// How an embedding host wants Node invoked for lifecycle scripts. When
    /// set, it seeds the install's runtime slot
    /// ([`crate::runtime::seed_install_embedder_runtime`]) so scripts invoke
    /// that Node and find it on PATH — aube does no runtime resolution of its
    /// own. Takes precedence over any process-wide
    /// [`crate::runtime::set_embedder_runtime`]. `None` falls back to the
    /// process-wide runtime, else aube's normal switching / PATH fallback.
    pub embedder_runtime: Option<crate::runtime::EmbedderRuntime>,
}

/// Under `strict-peer-dependencies`, which pnpm checks the peers of what a command resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerCheck {
    /// `install` and `dedupe`, and what installs by itself.
    Every,
    /// `add` and `update`.
    Since12,
    /// `remove`.
    None,
}

/// The stage list a command runs in each project whose own hooks it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectStages {
    /// pnpm's install of the project: [`aube_scripts::PROJECT_LIFECYCLE_HOOKS`],
    /// or [`aube_scripts::PROJECT_INSTALL_HOOKS`] when devDependencies are
    /// left out.
    Install,
    /// pnpm's `add` (`InstallSome`): [`aube_scripts::PROJECT_INSTALL_HOOKS`]
    /// alone.
    InstallSome,
    /// npm's scripts for a bare `npm install` / `npm ci`:
    /// [`aube_scripts::NPM_PROJECT_HOOKS`] at the root and
    /// [`aube_scripts::NPM_MEMBER_HOOKS`] in workspace members, devDependencies
    /// or not, and no `pnpm:devPreinstall`. Set by an embedder mirroring a
    /// typed npm command.
    Npm,
    /// pnpm's `rebuild` up to 11: [`aube_scripts::PNPM_REBUILD_HOOKS`], without
    /// `prepare` when devDependencies are left out.
    PnpmRebuild,
    /// npm's `rebuild`: [`aube_scripts::DEP_LIFECYCLE_HOOKS`] at the root and
    /// [`aube_scripts::NPM_MEMBER_HOOKS`] in workspace members.
    NpmRebuild,
}

impl ProjectStages {
    pub(crate) fn hooks(
        self,
        include_dev: bool,
        is_root: bool,
    ) -> &'static [aube_scripts::LifecycleHook] {
        match self {
            Self::Install if include_dev => &aube_scripts::PROJECT_LIFECYCLE_HOOKS,
            Self::Install | Self::InstallSome => &aube_scripts::PROJECT_INSTALL_HOOKS,
            Self::Npm if is_root => &aube_scripts::NPM_PROJECT_HOOKS,
            Self::PnpmRebuild if include_dev => &aube_scripts::PNPM_REBUILD_HOOKS,
            Self::PnpmRebuild => aube_scripts::PNPM_REBUILD_HOOKS.split_last().unwrap().1,
            Self::NpmRebuild if is_root => &aube_scripts::DEP_LIFECYCLE_HOOKS,
            Self::Npm | Self::NpmRebuild => &aube_scripts::NPM_MEMBER_HOOKS,
        }
    }
}

impl InstallOptions {
    /// Record the command's `--ignore-scripts[=bool]`. There is no field for
    /// it: the install resolves `ignoreScripts`, flag included, from its
    /// settings context, so `None` (and a caller that never calls this) leaves
    /// the answer to the project's configuration rather than to "run them".
    pub fn set_ignore_scripts(&mut self, flag: Option<bool>) {
        self.cli_flags
            .extend(crate::commands::ignore_scripts_flag(flag));
    }

    /// The pnpmfiles this install runs in `cwd`.
    pub(super) fn pnpmfiles(
        &self,
        cwd: &std::path::Path,
    ) -> miette::Result<crate::pnpmfile::Pnpmfiles> {
        let flags = crate::pnpmfile::PnpmfileFlags {
            ignore: self.ignore_pnpmfile,
            local: self.pnpmfile.clone(),
            global: self.global_pnpmfile.clone(),
        };
        flags.resolve(cwd, &self.cli_flags)
    }

    /// Construct with the given frozen mode and all other flags at their
    /// defaults. Used by commands that chain into install (`add`, `remove`,
    /// `update`, `ensure_installed`) where none of the install-specific flags
    /// apply.
    pub fn with_mode(mode: FrozenMode) -> Self {
        Self {
            project_dir: None,
            register_in_store: true,
            mode,
            rewrite_lockfile: false,
            dep_selection: DepSelection::All,
            ignore_pnpmfile: None,
            pnpmfile: None,
            global_pnpmfile: None,
            picks: Default::default(),
            placements: Default::default(),
            picks_anew: false,
            stays_in_project: false,
            clean: false,
            pre_resolution_hook_already_ran: false,
            root_preinstall_already_ran: false,
            dry_run: false,
            lockfile_only: false,
            merge_git_branch_lockfiles: false,
            dangerously_allow_all_builds: false,
            network_mode: crate::commands::global_network_mode(),
            minimum_release_age_override: None,
            revalidate_release_policy: false,
            locked_versions_checked: false,
            strict_no_lockfile: false,
            force: false,
            cli_flags: Vec::new(),
            env_snapshot: aube_settings::values::capture_env(),
            git_prepare_depth: 0,
            inherited_build_policy: None,
            source_scripts: None,
            build_policy_override: None,
            workspace_filter: aube_workspace::selector::EffectiveFilter::default(),
            // Off for a command that installs for its own purpose, such as
            // dlx or patch. One that pnpm runs the projects' hooks for turns
            // them on, and says for which projects.
            skip_root_lifecycle: true,
            // Chained callers opt in individually. pnpm runs this hook for
            // add/update, but not for unrelated internal installs.
            lifecycle_importers: None,
            project_stages: ProjectStages::Install,
            run_dev_preinstall: false,
            script_command: "install",
            peer_check: PeerCheck::Every,
            // Default `false`. `aube add` and `aube update` flip
            // this on at construction. Other chained callers
            // (remove, dedupe, patch_commit, ...) leave it off so
            // their chained install relies on the install-time
            // routing (fresh-resolution detection / mirror
            // fallback) instead of an unconditional API hit.
            osv_transitive_check: false,
            control: super::InstallControl::default(),
            embedder_runtime: None,
        }
    }
}

impl From<FrozenMode> for InstallOptions {
    fn from(mode: FrozenMode) -> Self {
        Self::with_mode(mode)
    }
}

#[cfg(test)]
mod embedder_override_tests {
    use super::EmbedderInstallOverrides;

    #[test]
    fn overrides_beat_environment_and_project_settings() {
        let cache_dir = std::path::PathBuf::from("/host/cache");
        let store_dir = std::path::PathBuf::from("/host/store");
        let overrides = EmbedderInstallOverrides {
            use_global_virtual_store: Some(false),
            cache_dir: Some(cache_dir.clone()),
            store_dir: Some(store_dir.clone()),
        };
        let mut cli = Vec::new();
        overrides.append_to(&mut cli);
        let env = vec![
            (
                "npm_config_enable_global_virtual_store".to_string(),
                "true".to_string(),
            ),
            ("npm_config_cache_dir".to_string(), "/env/cache".to_string()),
            ("npm_config_store_dir".to_string(), "/env/store".to_string()),
        ];
        let npmrc = vec![
            ("enableGlobalVirtualStore".to_string(), "true".to_string()),
            ("cacheDir".to_string(), "/project/cache".to_string()),
            ("storeDir".to_string(), "/project/store".to_string()),
        ];
        let workspace = std::collections::BTreeMap::new();
        let empty_yaml = std::collections::BTreeMap::new();
        let ctx = aube_settings::ResolveCtx {
            managed_aube_config: &[],
            project_aube_config: &[],
            project_npmrc: &npmrc,
            project_config: &[],
            user_aube_config: &[],
            user_npmrc: &[],
            workspace_yaml: &workspace,
            global_config_yaml: &empty_yaml,
            env: &env,
            cli: &cli,
            embedder_defaults: &[],
        };

        assert_eq!(
            aube_settings::resolved::enable_global_virtual_store(&ctx),
            Some(false)
        );
    }
}
