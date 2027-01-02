pub(crate) mod build_flags;
mod filtered;
mod global;
mod manifest;
mod request;
mod settled;
mod spec;
mod supply_chain;

use super::{install, rollback};
use crate::diagnostic::IntoDiagnostic;
use build_flags::{
    apply_allow_build_flags, apply_deny_build_flags, parse_allow_build_value,
    parse_deny_build_value, reject_conflicting_build_flags,
};
use manifest::{AddManifestOptions, ProjectPicks, flag_pair, update_manifest_for_add};
use miette::{Context, miette};
pub use request::Placements;
pub(crate) use settled::save_settled_ranges;

/// Options for embedders that need npm-style `install(dir, { add })`
/// semantics without routing through clap or process-global cwd state.
#[derive(Debug, Clone, Default)]
pub struct AddToProjectOptions {
    /// Save packages to `devDependencies`.
    pub save_dev: bool,
    /// Save concrete versions instead of applying the configured save prefix.
    pub save_exact: bool,
    /// Save packages to `optionalDependencies`.
    pub save_optional: bool,
    /// Save packages to `peerDependencies`. Combine with [`Self::save_dev`]
    /// to install the peer locally for development as well.
    pub save_peer: bool,
    /// Skip root and dependency lifecycle scripts regardless of project
    /// policy. `false` leaves it to the project's `ignoreScripts` setting.
    pub ignore_scripts: bool,
    /// Ignore install freshness state and re-resolve/relink the project.
    pub force: bool,
    /// Allow dependency lifecycle scripts without the normal allowlist.
    pub dangerously_allow_all_builds: bool,
    /// Refuse network access and resolve exclusively from local caches.
    pub offline: bool,
    /// Dependency sections to materialize for this invocation.
    pub dep_selection: install::DepSelection,
    /// Force a live transitive OSV check even when resolution reused every
    /// version from the existing lockfile.
    pub osv_transitive_check: bool,
    /// Invocation-scoped output and cancellation controls for embedders.
    pub control: install::InstallControl,
    /// How an embedding host wants Node invoked for lifecycle scripts (see
    /// [`crate::commands::install::InstallOptions::embedder_runtime`]).
    /// `None` falls back to the process-wide
    /// [`crate::runtime::set_embedder_runtime`], else aube's own runtime
    /// resolution. Matches the `runtime` field on
    /// [`crate::embed::InstallOptions`].
    pub runtime: Option<crate::runtime::EmbedderRuntime>,
}

/// Point the chained install at the projects whose own hooks pnpm 12 runs
/// after an `add` (`projects_running_own_scripts` for `InstallSome`): in a
/// workspace, the root — which pnpm pushes into every run — and the projects
/// the add edited, all with the install stages alone. When those together
/// cover the whole workspace, only a pushed-in root runs. Outside a
/// workspace, none do.
pub(super) fn apply_add_lifecycle(
    opts: &mut install::InstallOptions,
    edited: &[std::path::PathBuf],
) -> miette::Result<()> {
    let Some(first) = edited.first() else {
        return Ok(());
    };
    let Some(root) = crate::dirs::find_workspace_root(first) else {
        return Ok(());
    };
    let members = aube_workspace::find_workspace_packages(&root)
        .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
    if members.is_empty() {
        return Ok(());
    }
    let mut edited_keys = std::collections::BTreeSet::new();
    for dir in edited {
        edited_keys.insert(super::workspace_importer_path(&root, dir)?);
    }
    let root_pushed_in = !edited_keys.contains(".");
    // The root counts as covered whether edited or pushed in, which matters
    // when the workspace patterns list it (`.`) among the members.
    let mut covers_workspace = true;
    for dir in &members {
        let key = super::workspace_importer_path(&root, dir)?;
        covers_workspace &= key == "." || edited_keys.contains(&key);
    }
    let importers = if !covers_workspace {
        let mut importers = edited_keys;
        importers.insert(".".to_string());
        importers
    } else if root_pushed_in {
        std::collections::BTreeSet::from([".".to_string()])
    } else {
        return Ok(());
    };
    opts.skip_root_lifecycle = false;
    opts.lifecycle_importers = Some(importers);
    opts.project_stages = install::ProjectStages::InstallSome;
    Ok(())
}

/// Have the chained install take what `add` picked for the project at
/// `project_dir`.
fn install_picks(
    opts: &mut install::InstallOptions,
    project_dir: &std::path::Path,
    picks: ProjectPicks,
) -> miette::Result<()> {
    // Not the lock's directory: Windows spells a canonical path in another way.
    let root = crate::dirs::find_workspace_root(project_dir);
    let root = root.as_deref().unwrap_or(project_dir);
    let importer = super::workspace_importer_path(root, project_dir)?;
    opts.picks_anew |= picks.anew;
    opts.placements.insert(importer.clone(), picks.placements);
    let all = &mut opts.picks;
    all.projects.insert(importer, picks.project);
    for (catalog, picks) in picks.catalogs {
        all.catalogs.entry(catalog).or_default().extend(picks);
    }
    Ok(())
}

/// Resolve, save, and install packages in an explicitly selected project.
///
/// This is the in-process counterpart to [`run`] for embedders. It holds the
/// project lock across both manifest mutation and installation, and never
/// consults or changes the process-global logical cwd. Any failure, cancellation
/// included, rolls the manifest and lockfile back to their pre-call bytes,
/// matching CLI `add`.
pub async fn add_to_project(
    project_dir: &std::path::Path,
    packages: &[String],
    options: AddToProjectOptions,
) -> miette::Result<()> {
    add_to_project_with_overrides(
        project_dir,
        packages,
        options,
        install::EmbedderInstallOverrides::default(),
    )
    .await
}

pub(crate) async fn add_to_project_with_overrides(
    project_dir: &std::path::Path,
    packages: &[String],
    options: AddToProjectOptions,
    overrides: install::EmbedderInstallOverrides,
) -> miette::Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    // The lock and the install below name the project by its real path.
    let project_dir = crate::dirs::canonicalize(project_dir)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to find {}", project_dir.display()))?;
    let project_dir = project_dir.as_path();
    // Adding to a workspace member mutates that member's manifest, but the
    // subsequent install owns the workspace-root lockfile and virtual store.
    // Serialize on the same root lock as the CLI add path.
    let lock = super::take_install_project_lock(project_dir)?;
    options.control.check_cancelled()?;
    let mut setting_overrides = Vec::new();
    overrides.append_to(&mut setting_overrides);
    let mut snapshot = rollback::Snapshot::default();
    snapshot.capture_project(project_dir)?;
    snapshot.capture_install_root(lock.project_dir())?;
    let mutation_control = options.control.clone();
    let mutation_result = install::control::scope(options.control.clone(), async {
        tokio::select! {
            biased;
            _ = mutation_control.cancelled() => {
                mutation_control.check_cancelled().map(|()| ProjectPicks::default())
            }
            result = async {
                let manifest_options = AddManifestOptions {
                    save_dev: options.save_dev,
                    save_exact: options.save_exact.then_some(true),
                    save_prefix: None,
                    save_optional: options.save_optional,
                    save_peer: options.save_peer,
                    save_prod: false,
                    save_types: Some(false),
                    network_mode: if options.offline {
                        aube_registry::NetworkMode::Offline
                    } else {
                        aube_registry::NetworkMode::Online
                    },
                    save_catalog: None,
                    workspace_protocol_override: None,
                    from_workspace: false,
                    setting_overrides: setting_overrides.clone(),
                    convention: aube_util::engine_context().add_convention,
                };
                if !options.offline {
                    supply_chain::run_cli_name_gates(
                        lock.project_dir(),
                        &request::new_to_some([project_dir], packages, &manifest_options)?,
                        Default::default(),
                        crate::commands::add_supply_chain::LowDownloadPrompt::Host(
                            options.control.clone(),
                        ),
                        &setting_overrides,
                    )
                    .await?;
                }
                update_manifest_for_add(project_dir, packages, manifest_options, false).await
            } => result,
        }
    })
    .await;
    let install_options = mutation_result.and_then(|picks| {
        let mut install_options = install::InstallOptions::with_mode(install::FrozenMode::Fix);
        install_picks(&mut install_options, project_dir, picks)?;
        apply_add_lifecycle(&mut install_options, &[project_dir.to_path_buf()])?;
        Ok(install_options)
    });
    let operation_result = match install_options {
        Err(error) => Err(error),
        Ok(mut install_options) => {
            install_options.project_dir = Some(project_dir.to_path_buf());
            install_options.set_ignore_scripts(options.ignore_scripts.then_some(true));
            install_options.run_dev_preinstall = true;
            install_options.script_command = "add";
            install_options.peer_check = install::PeerCheck::Since12;
            install_options.force = options.force;
            install_options.dep_selection = options.dep_selection;
            install_options.osv_transitive_check = options.osv_transitive_check && !options.offline;
            apply_dangerously_allow_all_builds(
                &mut install_options,
                options.dangerously_allow_all_builds.then_some(true),
            );
            install_options.control = options.control;
            install_options.embedder_runtime = options.runtime;
            install_options.cli_flags.extend(setting_overrides);
            if options.offline {
                install_options.network_mode = aube_registry::NetworkMode::Offline;
            }
            install::run_with_project_lock(install_options, &lock).await
        }
    };
    let mut ignored_builds = None;
    if let Err(error) = install::defer_ignored_builds(operation_result, &mut ignored_builds) {
        let cancelled = error
            .code()
            .is_some_and(|code| code.to_string() == aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED);
        let restored = snapshot.restore();
        if cancelled && let Some(restore_error) = restored.errors.first() {
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_INSTALL_CANCELLED,
                "install cancelled and project rollback failed: {restore_error:#}"
            ));
        }
        rollback::warn_restore_failures(&restored.errors);
        return Err(error);
    }
    ignored_builds.map_or(Ok(()), Err)
}

#[derive(Debug, Clone, usage_rs::Args)]
pub struct AddArgs {
    /// Packages to add, such as `react`, `react@19`, or a tarball's URL.
    #[usage(arg, name = "PACKAGE")]
    pub packages: Vec<String>,
    /// Save to `devDependencies`.
    #[usage(short = 'D', long)]
    pub save_dev: bool,
    /// Save the exact version, with no `^`.
    #[usage(short = 'E', long, overrides = "--no-save-exact")]
    pub save_exact: bool,
    /// Install globally instead of in the project.
    ///
    /// Installs into the global package directory and links its
    /// binaries into the global bin directory. Each package gets an
    /// install of its own. Those of a comma-separated list, `a,b`, share
    /// one, and are replaced and removed together.
    #[usage(short = 'g', long)]
    pub global: bool,
    /// Save to `optionalDependencies`.
    #[usage(short = 'O', long)]
    pub save_optional: bool,
    /// Save to `dependencies`.
    ///
    /// That is where a new package goes anyway. A dependency the project
    /// already has stays in its section unless a flag names another one, so
    /// this moves one there from `devDependencies` or `optionalDependencies`.
    #[usage(short = 'P', long)]
    pub save_prod: bool,
    /// Approve this package's build scripts.
    ///
    /// Writes `allowBuilds: { <pkg>: true }` into the workspace yaml
    /// (or `package.json#aube.allowBuilds`) before the install runs,
    /// so the named package's `preinstall` / `install` / `postinstall`
    /// scripts execute on this invocation. Repeatable — pass the flag
    /// once per package. Mirrors `pnpm add --allow-build=<pkg>`.
    ///
    /// Conflicts with `--no-save`, which only snapshots `package.json`
    /// and the lockfile and would leave an orphaned approval in the
    /// workspace yaml on restore. Also conflicts with `--deny-build` for
    /// the same package name.
    #[usage(
        long = "allow-build",
        value_name = "PKG",
        conflicts = "--no-save",
        require_equals = true,
        validate = "value != ''",
        validate_error = "The --allow-build flag is missing a package name. Please specify the package name(s) that are allowed to run installation scripts."
    )]
    pub allow_build: Vec<String>,
    /// Skip the low-downloads, new-name, and similar-name checks for this run.
    ///
    /// `aube add` looks up each candidate's weekly download count and
    /// prompts (interactive) or fails (CI) when the count is below
    /// `lowDownloadThreshold`. This flag also clears the two checks that
    /// have flags of their own, `--allow-similar-name` and
    /// `--allow-new-name`. It is intended for cases where you've already
    /// verified the package out-of-band. It does not affect the OSV
    /// malicious-package check, which remains a hard block.
    #[usage(long)]
    pub allow_low_downloads: bool,
    /// Allow a package whose name was first published recently.
    ///
    /// `aube add` prompts (interactive) or fails (CI) when a name was first
    /// published within `minimumPackageAge`. The similar-name and
    /// `lowDownloadThreshold` checks still run. List the package in
    /// `allowedUnpopularPackages` to keep it allowed.
    #[usage(long)]
    pub allow_new_name: bool,
    /// Allow a package whose name resembles a popular one's.
    ///
    /// `aube add` prompts (interactive) or fails (CI) when a name closely
    /// resembles a top-100,000 npm package. The new-name and
    /// `lowDownloadThreshold` checks still run. List the package in
    /// `allowedUnpopularPackages` to keep it allowed.
    #[usage(long)]
    pub allow_similar_name: bool,
    /// Run the build scripts of every dependency.
    ///
    /// Bypasses the `allowBuilds` allowlist for this invocation. Do not
    /// use in CI. Mirrors pnpm's `--dangerously-allow-all-builds`.
    #[usage(long, overrides = "--no-dangerously-allow-all-builds")]
    pub dangerously_allow_all_builds: bool,
    /// Refuse this package's build scripts.
    ///
    /// Writes `allowBuilds: { <pkg>: false }` into the workspace yaml
    /// (or `package.json#aube.allowBuilds`) before the install runs,
    /// so the named package's lifecycle scripts stay skipped without
    /// tripping `strictDepBuilds=true`. Repeatable — pass the flag
    /// once per package.
    ///
    /// Conflicts with `--no-save`, which only snapshots `package.json`
    /// and the lockfile and would leave an orphaned denial in the
    /// workspace yaml on restore. Also conflicts with `--allow-build` for
    /// the same package name and with `--dangerously-allow-all-builds`.
    #[usage(
        long = "deny-build",
        value_name = "PKG",
        conflicts("--no-save", "--dangerously-allow-all-builds"),
        require_equals = true,
        validate = "value != ''",
        validate_error = "The --deny-build flag is missing a package name. Please specify the package name(s) that are denied from running installation scripts."
    )]
    pub deny_build: Vec<String>,
    /// Use this pnpmfile before the project's.
    ///
    /// Mirrors pnpm's `--global-pnpmfile <path>`, which `pnpm add`
    /// documents alongside `install`. `add` chains an install, and it is
    /// that install which runs the hooks, so these three exist to steer
    /// it rather than to do anything here.
    #[usage(long, value_name = "PATH")]
    pub global_pnpmfile: Option<std::path::PathBuf>,
    /// Use no pnpmfile.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_pnpmfile: Option<bool>,
    /// Skip lifecycle scripts, the project's own included.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Update `package.json` and the lockfile, and leave `node_modules` alone.
    ///
    /// The manifest still gains the new dependency and the lockfile is
    /// updated to match; only the on-disk `node_modules` link pass is
    /// skipped. Mirrors `pnpm add --lockfile-only` — handy for tooling
    /// (Dependabot and friends) that only needs the lockfile refreshed.
    // Declared here (between `--ignore-scripts` and the `--no-*` flags) to keep
    // the default-heading long-only flags alphabetically ordered, which
    // `cli_ordering_tests::test_cli_ordering` enforces.
    #[usage(long, conflicts = "--no-save")]
    pub lockfile_only: bool,
    /// pnpm's `--dangerously-allow-all-builds=false`: keep the allowlist
    /// whatever `dangerouslyAllowAllBuilds` is set to.
    #[usage(long, hide, overrides = "--dangerously-allow-all-builds")]
    pub no_dangerously_allow_all_builds: bool,
    /// Install without changing `package.json` or the lockfile.
    ///
    /// Snapshots `package.json` and the lockfile, links the named
    /// packages into `node_modules`, and then restores both files —
    /// so the dependency is usable for the current process but the
    /// project's committed state is untouched.
    ///
    /// Handy for one-off experiments and for scripts that install a
    /// tool transiently. Mirrors `pnpm add --no-save`. Conflicts with
    /// `-g`/`--global`, which has to persist the install to its global
    /// manifest.
    #[usage(long, conflicts = "--global")]
    pub no_save: bool,
    /// pnpm's `--save-exact=false`: apply the save prefix whatever
    /// `save-exact` is set to.
    #[usage(long, hide, overrides = "--save-exact")]
    pub no_save_exact: bool,
    /// Don't save the matching `@types/*` package.
    #[usage(long, overrides = "--save-types")]
    pub no_save_types: bool,
    /// Save a version range instead of `workspace:`.
    ///
    /// Forces the manifest specifier into a registry-style spec
    /// (`^<version>`) for this invocation, even when
    /// `linkWorkspacePackages` matched a local sibling. The install
    /// pipeline still prefers the local workspace copy at resolve
    /// time — this flag only controls what's written to
    /// `package.json`. Mirrors `pnpm add --no-save-workspace-protocol`.
    #[usage(long, overrides = "--save-workspace-protocol")]
    pub no_save_workspace_protocol: bool,
    /// Use this pnpmfile instead of the project's.
    ///
    /// Mirrors pnpm's `--pnpmfile <path>`; relative paths resolve
    /// against the project root. Like the two flags above it, this
    /// steers the install `add` chains rather than acting here.
    #[usage(long, value_name = "PATH")]
    pub pnpmfile: Option<std::path::PathBuf>,
    /// Leave `devDependencies` out of `node_modules`.
    #[usage(long, long = "production")]
    pub prod: bool,
    /// Save the version to the workspace's default catalog.
    ///
    /// `package.json` gets `catalog:`, and a package the catalog doesn't
    /// list yet gets an entry with the range. An entry that has the package
    /// in another range stays, and the range goes to `package.json`. Mirrors
    /// `pnpm add --save-catalog`.
    ///
    /// Packages of the workspace and paths stay out of catalogs.
    ///
    /// Conflicts with `--no-save`.
    #[usage(long, conflicts("--save-catalog-name", "--no-save"))]
    pub save_catalog: bool,
    /// Save the version to this named catalog.
    ///
    /// Like `--save-catalog`, for the catalog `catalogs.<name>`:
    /// `package.json` gets `catalog:<name>`. Mirrors
    /// `pnpm add --save-catalog-name=<name>`.
    #[usage(long, value_name = "NAME", conflicts = "--no-save")]
    pub save_catalog_name: Option<String>,
    /// Save to `peerDependencies`, and to `devDependencies` too unless the project uses npm.
    ///
    /// By convention you usually pair this with `--save-dev` so the
    /// peer is also installed for local development; that's what pnpm
    /// does.
    #[usage(long, conflicts = "--save-optional")]
    pub save_peer: bool,
    /// Save a new version with `^`, `~`, or `=` in front, or with nothing.
    ///
    /// Overrides the `save-prefix` setting. A range you type yourself or
    /// already have in `package.json` keeps its own.
    #[usage(long, value_name = "PREFIX", overrides = "--tilde")]
    pub save_prefix: Option<String>,
    /// Also save the matching `@types/*` package to `devDependencies`.
    ///
    /// For each registry package that ships no TypeScript types, looks
    /// up its DefinitelyTyped package (`@scope/pkg` becomes
    /// `@types/scope__pkg`) and saves its newest release on the same
    /// major version. Nothing is added for a package that declares
    /// `types`, `typings` or a `types` condition on its root export, for
    /// an `@types/*` package, when the project already lists the `@types`
    /// package, or when the registry has no matching release.
    #[usage(long, conflicts = "--global", overrides = "--no-save-types")]
    pub save_types: bool,
    /// Save a workspace package as `workspace:`.
    ///
    /// Only meaningful when `linkWorkspacePackages` (or a workspace
    /// sibling already exists for the named package). With this flag
    /// the entry written to `package.json` is `workspace:^` (rolling)
    /// or `workspace:^<version>` (pinned), depending on the resolved
    /// `saveWorkspaceProtocol` value.
    #[usage(long, overrides = "--no-save-workspace-protocol")]
    pub save_workspace_protocol: bool,
    /// Same as `--save-prefix=~`.
    #[usage(long, overrides = "--save-prefix")]
    pub tilde: bool,
    /// Add only packages of the workspace.
    ///
    /// Each one is linked and saved as `workspace:*`, or with the operator
    /// of the range given for it. A name that no project of the workspace
    /// has is an error.
    #[usage(long, conflicts = "--global")]
    pub workspace: bool,
    /// Add to the workspace root package.
    ///
    /// Applies regardless of the current working directory: walks up
    /// from cwd looking for `aube-workspace.yaml`, `pnpm-workspace.yaml`,
    /// or a `package.json` with a `workspaces` field and runs the add
    /// against that directory.
    #[usage(short = 'w', long, conflicts = "--global")]
    pub workspace_root: bool,
    /// Allow adding dependencies directly to the workspace root.
    ///
    /// By default aube refuses to add dependencies to the root
    /// `package.json` of a workspace (a directory containing
    /// `aube-workspace.yaml`, `pnpm-workspace.yaml`, or a `package.json`
    /// with a `workspaces` field) because deps added there end up
    /// shared by every package and usually reflect a mistake. Pass
    /// this flag to opt in. Mirrors `pnpm add -W`.
    #[usage(short = 'W', long)]
    pub ignore_workspace_root_check: bool,
    #[usage(flatten)]
    pub cache: crate::cli_args::OfflineArgs,
    #[usage(flatten)]
    pub lockfile: crate::cli_args::HiddenLockfileArgs,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
    #[usage(flatten)]
    pub virtual_store: crate::cli_args::VirtualStoreArgs,
}

impl AddArgs {
    /// What `--save-prefix` or `--tilde` asks for.
    fn prefix(&self) -> Option<String> {
        let tilde = self.tilde.then(|| "~".to_string());
        tilde.or_else(|| self.save_prefix.clone())
    }
}

pub async fn run(
    args: AddArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    args.cache.install_overrides();
    args.network.install_overrides();
    args.lockfile.install_overrides();
    args.virtual_store.install_overrides();
    if !filter.is_empty() && !args.global && !args.workspace_root {
        return filtered::run(args, &filter).await;
    }

    let save_prefix = args.prefix();
    let AddArgs {
        packages,
        global,
        save_dev,
        save_optional,
        save_prod,
        save_exact,
        no_save_exact,
        save_prefix: _,
        tilde: _,
        save_peer,
        save_types,
        no_save_types,
        save_workspace_protocol,
        no_save_workspace_protocol,
        workspace,
        workspace_root,
        global_pnpmfile,
        ignore_pnpmfile,
        pnpmfile,
        ignore_scripts,
        no_save,
        ignore_workspace_root_check,
        lockfile_only,
        prod,
        save_catalog,
        save_catalog_name,
        allow_build,
        allow_similar_name,
        allow_new_name,
        allow_low_downloads,
        dangerously_allow_all_builds,
        no_dangerously_allow_all_builds,
        deny_build,
        cache,
        lockfile,
        network,
        virtual_store,
    } = args;
    let save_exact = flag_pair(save_exact, no_save_exact);
    let dangerously_allow_all_builds = flag_pair(
        dangerously_allow_all_builds,
        no_dangerously_allow_all_builds,
    );
    for value in &allow_build {
        parse_allow_build_value(value).map_err(|error| miette!("{error}"))?;
    }
    for value in &deny_build {
        parse_deny_build_value(value).map_err(|error| miette!("{error}"))?;
    }
    let save_catalog_target = save_catalog_name.or_else(|| {
        if save_catalog {
            Some("default".to_string())
        } else {
            None
        }
    });
    let packages = &packages[..];
    if packages.is_empty() {
        return Err(miette!("no packages specified"));
    }
    reject_conflicting_build_flags(&allow_build, &deny_build)?;

    if global {
        // Resolve the pnpmfile paths against the CALLER's cwd before
        // handing them over: the global path chdirs into a throwaway
        // install dir, and a relative path resolved after that hop would
        // name a file inside the temporary directory.
        //
        // A deliberate divergence, not an oversight. pnpm resolves every
        // pnpmfile path against the project PREFIX — `pathAbsolute(path,
        // prefix)` in 11, and measured identical on 10.15.1, where `pnpm
        // -C proj install --pnpmfile hooks.cjs` fails with `pnpmfile at
        // "proj/hooks.cjs" is not found` for a file sitting in the cwd.
        // Copying that would make the flag dead here rather than
        // compatible: pnpm's global prefix is a stable `$PNPM_HOME/global`
        // a user can drop a file into, while ours is `<pkg_dir>/<pid>-<ts>`
        // (`global.rs`), created and removed per invocation, so no
        // relative path could ever resolve inside it.
        //
        // A cwd this process cannot read is a failure the install itself
        // would hit moments later, so leaving the path relative there is
        // no worse and keeps this from being the error the user sees.
        let caller_cwd = crate::dirs::cwd().ok();
        let absolutise = |p: std::path::PathBuf| -> std::path::PathBuf {
            match &caller_cwd {
                Some(dir) if !p.is_absolute() => dir.join(p),
                _ => p,
            }
        };
        return global::run_global(
            packages,
            global::GlobalAddOptions {
                allow_build,
                allow_similar_name,
                allow_new_name,
                allow_low_downloads,
                cache,
                dangerously_allow_all_builds,
                deny_build,
                pnpmfile: pnpmfile.map(absolutise),
                global_pnpmfile: global_pnpmfile.map(absolutise),
                ignore_pnpmfile,
                ignore_scripts,
                lockfile,
                network,
                virtual_store,
            },
        )
        .await;
    }

    // `--workspace-root` / `-w`: redirect the add at the workspace root
    // (directory containing `aube-workspace.yaml` / `pnpm-workspace.yaml`)
    // before anything reads `dirs::cwd()`. We chdir into it so the
    // downstream install pipeline treats the root as the project.
    if workspace_root {
        let start = std::env::current_dir()
            .into_diagnostic()
            .wrap_err("failed to read current dir")?;
        let root = super::find_workspace_root(&start).wrap_err("--workspace-root")?;
        if root != start {
            std::env::set_current_dir(&root)
                .into_diagnostic()
                .wrap_err_with(|| format!("failed to chdir into {}", root.display()))?;
        }
        crate::dirs::set_cwd(&root)?;
    }

    // pnpm `install <pkg>` (= aube `add <pkg>`) creates an empty
    // package.json when run in a directory with no manifest, so users
    // can bootstrap a project with a single command. Match that: if no
    // ancestor has a package.json (within the home boundary), write a
    // minimal `{}` in cwd before resolving the project root. The
    // `--global`/`-g` path returned earlier; `--workspace-root` already
    // redirected to a known root above.
    let initial_cwd = crate::dirs::cwd()?;
    if crate::dirs::find_project_root(&initial_cwd).is_none() {
        std::fs::write(initial_cwd.join("package.json"), "{}\n")
            .into_diagnostic()
            .wrap_err("failed to create package.json")?;
    }
    let cwd = crate::dirs::project_root()?;

    // Refuse to add into a workspace root unless the caller opts out.
    // Matches pnpm: deps added here are shared by every workspace
    // package and usually reflect a mistake. `-W` /
    // `--ignore-workspace-root-check` bypasses the check, and `-w` /
    // `--workspace-root` implies the bypass since the user explicitly
    // targeted the root. pnpm goes by how many patterns the workspace
    // declares, whatever they match: with a single one, `.` or
    // `packages/*`, it adds.
    if !ignore_workspace_root_check && !workspace_root {
        // `WorkspaceConfig::load` already returns an empty `packages`
        // list when no yaml exists, so propagating errors here only
        // surfaces genuine yaml problems (permission denied, malformed
        // YAML) instead of silently letting `add` proceed against what
        // might actually be a workspace root.
        let ws = aube_manifest::WorkspaceConfig::load(&cwd)
            .map_err(miette::Report::new)
            .wrap_err("failed to read workspace config")?;
        // `package.json` read errors fall through intentionally: the
        // install pipeline below re-reads and parses the same file and
        // surfaces a richer miette diagnostic pointing at the offending
        // byte. Duplicating that error here would double-report.
        let pkg_json_has_several = aube_manifest::PackageJson::from_path(&cwd.join("package.json"))
            .ok()
            .and_then(|m| m.workspaces)
            .is_some_and(|w| w.patterns().len() > 1);
        if ws.packages.len() > 1 || pkg_json_has_several {
            return Err(miette!(
                "refusing to add dependencies to the workspace root. \
                 If this is intentional, pass --ignore-workspace-root-check (-W)."
            ));
        }
    }

    let lock = super::take_install_project_lock(&cwd)?;

    // Snapshot before anything is written. A failed add leaves the project as
    // it found it, and `--no-save` restores after a successful one too, so the
    // new package is linked into `node_modules` while the committed project
    // state stays as the user wrote it. A member's add writes its own manifest
    // and the workspace root's lockfile, so both directories are captured.
    let mut snapshot = rollback::Snapshot::default();
    snapshot.capture_project(&cwd)?;
    snapshot.capture_install_root(lock.project_dir())?;

    let pipeline_result: miette::Result<()> = async {
        // `--allow-build=<pkg>` / `--deny-build=<pkg>` pre-review dep
        // lifecycle scripts as part of the add. The install pipeline
        // re-reads the map from disk, so writing before manifest mutation
        // keeps failure-mode reasoning local.
        if !allow_build.is_empty() {
            apply_allow_build_flags(&cwd, &allow_build)?;
        }
        if !deny_build.is_empty() {
            apply_deny_build_flags(&cwd, &deny_build)?;
        }

        // OSV / downloads gates fire pre-manifest-mutation — they're
        // human-intent signals that key off the typed package names,
        // so a refusal here leaves `package.json` untouched. The
        // Bun-style `securityScanner` is intentionally NOT called
        // here: it runs post-resolve from `install::run` against the
        // full resolved graph (matching Bun's contract), with
        // concrete versions + transitives the OSV/downloads probes
        // wouldn't see at this stage.
        let manifest_opts = AddManifestOptions {
            save_dev,
            save_exact,
            save_prefix,
            save_optional,
            save_peer,
            save_prod,
            save_types: flag_pair(save_types, no_save_types),
            network_mode: cache.mode(),
            save_catalog: save_catalog_target,
            workspace_protocol_override: flag_pair(
                save_workspace_protocol,
                no_save_workspace_protocol,
            ),
            from_workspace: workspace,
            setting_overrides: Vec::new(),
            convention: aube_util::engine_context().add_convention,
        };
        supply_chain::run_cli_name_gates(
            &cwd,
            &request::new_to_some([cwd.as_path()], packages, &manifest_opts)?,
            crate::commands::add_supply_chain::ReputationOverrides {
                similar_name: allow_similar_name,
                new_name: allow_new_name,
                low_downloads: allow_low_downloads,
            },
            crate::commands::add_supply_chain::LowDownloadPrompt::Terminal,
            &[],
        )
        .await?;

        let picks = update_manifest_for_add(&cwd, packages, manifest_opts, !no_save).await?;

        // 4. Run install. It re-reads the mutated package.json, runs the
        // resolver (reusing locked entries for unchanged specs), writes the
        // lockfile, and links node_modules in one pipeline. `Fix` mode is
        // the right semantic here: package.json just gained a new spec,
        // so the lockfile is by definition stale on that one entry — Prefer
        // would risk taking the from-lockfile fast path and missing the
        // new dep. Wrapping in a `Result` so the restore step below runs
        // even on failure — a network error mid-resolve would otherwise
        // leave the mutated `package.json` on disk, breaking `--no-save`.
        // `with_mode()` already skips root lifecycle hooks (chained-call
        // contract) so `aube add` doesn't re-run the root postinstall /
        // prepare on every invocation.
        // `osv_transitive_check = true` routes the resolved transitive
        // set through OSV's `MAL-*` batch query post-resolve, so a
        // malicious dep-of-dep fails the install with the same
        // `ERR_AUBE_MALICIOUS_PACKAGE` as the CLI-name gate above.
        let mut install_opts = install::InstallOptions::with_mode(super::chained_frozen_mode(
            install::FrozenMode::Fix,
        ));
        install_picks(&mut install_opts, &cwd, picks)?;
        apply_dangerously_allow_all_builds(&mut install_opts, dangerously_allow_all_builds);
        install_opts.set_ignore_scripts(ignore_scripts);
        install_opts.run_dev_preinstall = true;
        install_opts.script_command = "add";
        install_opts.peer_check = install::PeerCheck::Since12;
        apply_add_lifecycle(&mut install_opts, std::slice::from_ref(&cwd))?;
        install_opts.osv_transitive_check = true;
        // `--lockfile-only`: the resolver still runs and the lockfile +
        // manifest are written, but the linker never touches `node_modules`.
        install_opts.lockfile_only = lockfile_only;
        install_opts.dep_selection = install::DepSelection::from_flags(prod, false, false);
        // The chained install is what actually runs the hooks, so `add`'s
        // pnpmfile flags only mean anything once they land here.
        install_opts.pnpmfile = pnpmfile;
        install_opts.global_pnpmfile = global_pnpmfile;
        install_opts.ignore_pnpmfile = ignore_pnpmfile;
        install::run_with_project_lock(install_opts, &lock).await
    }
    .await;

    // An unapproved build is reported last and what was added stays, as in pnpm:
    // `approve-builds` goes on from there.
    let mut ignored_builds = None;
    let pipeline_result = install::defer_ignored_builds(pipeline_result, &mut ignored_builds);

    // Order matters: surface the pipeline error first when present —
    // it's the root cause and the restore errors are downstream
    // fallout. With no pipeline error, surface the first restore
    // failure (subsequent ones are usually variants of the same
    // filesystem problem).
    if pipeline_result.is_err() {
        snapshot.restore_after_failure();
        pipeline_result?;
    } else if no_save {
        let restored = snapshot.restore();
        if let Some(first) = restored.errors.into_iter().next() {
            return Err(first);
        }
        eprintln!("Restored package.json and lockfile (--no-save)");
    }
    ignored_builds.map_or(Ok(()), Err)
}

/// `None` leaves `dangerouslyAllowAllBuilds` to its setting.
pub(super) fn apply_dangerously_allow_all_builds(
    install_opts: &mut install::InstallOptions,
    flag: Option<bool>,
) {
    let Some(enabled) = flag else { return };
    install_opts.dangerously_allow_all_builds = enabled;
    install_opts.cli_flags.push((
        "dangerously-allow-all-builds".to_string(),
        enabled.to_string(),
    ));
}
