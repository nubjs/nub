use crate::commands::locked_versions::{LockedGate, LockedPolicy};
use crate::progress::InstallProgress;
use aube_lockfile::{
    DirectDep, DriftStatus, EditedLockfile, LinkChecks, LocalSource, LockfileGraph, LockfileKind,
    ProjectChecks, SectionPrecedence, UnlinkedMember, declared_dependencies,
};
use aube_registry::RegistryPackage;
use aube_resolver::{LockedReads, ReadPackageHook};
use aube_util::pkg::{MemberPick, PlainRanges};
use aube_util::{EngineContext, LockfileEdits};
use miette::{Context, miette};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::args::InstallOptions;
use super::frozen::FrozenMode;
use super::lockfile_write_overlap::{lockfile_graph_for_write, write_one};
use super::settings::{
    ResolverConfigInputs, configure_resolver, maybe_cleanup_unused_catalogs,
    stamp_pnpm_config_checksums,
};

/// The lockfile an install starts from.
#[derive(Default)]
pub(crate) struct PreParsedLockfile {
    pub parsed: Option<(LockfileGraph, LockfileKind)>,
    /// The file has Git conflict markers. `parsed` is then its two sides
    /// merged, or nothing when one of them doesn't parse, and the install
    /// writes a whole file even when the merge meets the manifest.
    pub conflicted: bool,
    /// The code and the text of the warning for a file that isn't taken as it is.
    note: Option<(&'static str, String)>,
}

impl PreParsedLockfile {
    pub(crate) fn warn(self) -> Self {
        if let Some((code, note)) = &self.note {
            tracing::warn!(code = *code, "{note}");
        }
        self
    }
}

pub(super) fn pre_parse_lockfile(
    mode: FrozenMode,
    cwd: &Path,
    manifest: &aube_manifest::PackageJson,
    parse_options: aube_lockfile::ParseOptions,
) -> miette::Result<PreParsedLockfile> {
    let mut error =
        match aube_lockfile::parse_lockfile_with_kind_and_options(cwd, manifest, parse_options) {
            Ok(parsed) => {
                return Ok(PreParsedLockfile {
                    parsed: Some(parsed),
                    ..Default::default()
                });
            }
            Err(aube_lockfile::Error::NotFound(_)) => return Ok(PreParsedLockfile::default()),
            Err(e) => e,
        };
    let merged = aube_lockfile::merge_conflicted_lockfile(cwd, manifest, parse_options);
    if let Some(Err(refused @ aube_lockfile::Error::OtherProjects(..))) = merged {
        error = refused;
    } else if let Some(merged) = merged {
        let outcome = match &merged {
            Ok(_) => "keeping the versions its two sides lock".to_string(),
            Err(e) => format!("regenerating from package.json ({e})"),
        };
        let note = format!(
            "the lockfile of {} contains Git conflict markers; {outcome}",
            cwd.display()
        );
        return Ok(PreParsedLockfile {
            parsed: merged.ok(),
            conflicted: true,
            note: Some((
                aube_codes::warnings::WARN_AUBE_LOCKFILE_CONFLICT_MARKERS,
                note,
            )),
        });
    }
    // Starting over would drop the other projects.
    let is_shared = matches!(error, aube_lockfile::Error::OtherProjects(..));
    if mode == FrozenMode::No && !is_shared {
        return Ok(PreParsedLockfile {
            note: Some((
                aube_codes::warnings::WARN_AUBE_LOCKFILE_IGNORED,
                format!("resolving without the lockfile: {error}"),
            )),
            ..Default::default()
        });
    }
    Err(miette::Report::new(error)).wrap_err("failed to parse lockfile")
}

/// The lockfile that a command other than `install` writes anew: that of the workspace at
/// `root`, or the one that its project `importer` has of its own, in the frame of `root`.
/// What stops an install from reading it stops the command, so that it never takes a
/// lockfile it can't read for none.
pub(crate) fn lockfile_to_update(
    root: &Path,
    importer: &str,
    manifest: &aube_manifest::PackageJson,
) -> miette::Result<PreParsedLockfile> {
    let mode = crate::commands::chained_frozen_mode(FrozenMode::Prefer);
    super::workspace::pre_parse_member_lockfile(mode, root, importer, manifest, Default::default())
}

/// Where an install goes on with a pnpm lockfile in place of the resolve that its mode asks
/// for. No pnpm resolves for `--no-frozen-lockfile` or `--force` while the lockfile says what
/// the projects do, and from 11.22 on it edits one that has all they ask for now.
#[derive(Clone, Copy, Default)]
pub(super) struct Reuse {
    pub keeps_current: bool,
    pub edits: Option<LockfileEdits>,
    /// See [`aube_lockfile::Changes::picks_lowest`].
    picks_lowest: bool,
}

impl Reuse {
    pub(super) fn of(
        opts: &InstallOptions,
        ctx: &aube_settings::ResolveCtx<'_>,
        locked: Option<&(LockfileGraph, LockfileKind)>,
    ) -> Self {
        let context = aube_util::engine_context();
        let Some((graph, LockfileKind::Pnpm)) = locked else {
            return Self::default();
        };
        if !context.read_branded_pnpm_config
            || aube_settings::resolved::prefer_frozen_lockfile(ctx) == Some(false)
            // The project's pnpm refuses it as it is.
            || context.checks_locked_subdependencies()
                && aube_resolver::lends_own_paths(graph, context.root_path_peers)
        {
            return Self::default();
        }
        let is_no = opts.mode == FrozenMode::No;
        // A resolve reads it from the registry.
        let lacks_integrity = is_no
            && graph
                .packages
                .values()
                .any(|pkg| pkg.integrity.is_none() && pkg.local_source.is_none() && !pkg.in_bundle);
        let edits = context.lockfile_edits().filter(|edits| match opts.mode {
            FrozenMode::Frozen => false,
            FrozenMode::Prefer => true,
            FrozenMode::No => !lacks_integrity && (!opts.force || edits.forced),
            FrozenMode::Fix => !opts.rewrite_lockfile,
        });
        Self {
            keeps_current: is_no && !lacks_integrity,
            edits: edits.filter(|_| !opts.picks_anew),
            picks_lowest: matches!(
                super::settings::resolve_resolution_mode(ctx),
                aube_resolver::ResolutionMode::LowestDirect
                    | aube_resolver::ResolutionMode::TimeBased
            ),
        }
    }
}

pub(super) struct LockfileOnlyInput<'a> {
    pub cwd: &'a Path,
    pub mode: FrozenMode,
    pub reuse: Reuse,
    pub manifest: &'a aube_manifest::PackageJson,
    pub manifests: &'a [(String, aube_manifest::PackageJson)],
    /// See [`SelectLockfileInput::manifests`].
    pub declared_manifests: &'a [(String, aube_manifest::PackageJson)],
    /// See [`crate::pnpmfile::ReadPackage`].
    pub read_package: Option<&'a mut Box<dyn ReadPackageHook>>,
    pub per_project_write_selection: Option<&'a std::collections::BTreeSet<String>>,
    pub ws_config: &'a aube_manifest::workspace::WorkspaceConfig,
    pub workspace_catalogs: &'a crate::commands::CatalogMap,
    pub settings_ctx: &'a aube_settings::ResolveCtx<'a>,
    pub dependency_policy: &'a aube_resolver::DependencyPolicy,
    pub lockfile_pre_parse: Option<&'a (LockfileGraph, LockfileKind)>,
    /// It has passed what a frozen install checks, so nothing is resolved.
    pub vetted: bool,
    /// See [`PreParsedLockfile::conflicted`].
    pub lockfile_conflicted: bool,
    pub revalidate_release_policy: bool,
    pub locked_policy: &'a LockedPolicy,
    pub start: ResolveStart<'a>,
    pub write_kind: LockfileKind,
    pub lockfile_enabled: bool,
    pub lockfile_include_tarball_url: bool,
    pub shared_workspace_lockfile: bool,
    pub has_workspace: bool,
    pub is_workspace_project: bool,
    pub pnpmfiles: &'a crate::pnpmfile::Pnpmfiles,
    /// See [`SelectLockfileInput::pnpmfile_checksum`].
    pub pnpmfile_checksum: &'a crate::pnpmfile::LockfileChecksum,
    pub network_mode: aube_registry::NetworkMode,
    pub minimum_release_age_override: Option<u64>,
    pub members: &'a aube_workspace::Members,
    pub missing_optionals: &'a MissingOptionals<'a>,
    pub write_lockfile: bool,
    pub peer_check: super::PeerCheck,
    pub rewrite_lockfile: bool,
    /// See [`aube_resolver::Resolver::with_peers_unlocked`].
    pub peers_unlocked: bool,
    pub picks: &'a aube_resolver::Picks,
    pub placements: &'a crate::commands::add::Placements,
    pub prog_ref: Option<&'a InstallProgress>,
}

pub(super) async fn run_lockfile_only(mut input: LockfileOnlyInput<'_>) -> miette::Result<()> {
    let read_package = input.read_package.take();
    let LockfileOnlyInput {
        cwd,
        mode,
        reuse,
        manifest,
        manifests,
        declared_manifests,
        ws_config,
        workspace_catalogs,
        settings_ctx,
        dependency_policy,
        lockfile_pre_parse,
        vetted,
        lockfile_conflicted,
        revalidate_release_policy,
        locked_policy,
        start,
        write_kind,
        lockfile_enabled,
        lockfile_include_tarball_url,
        shared_workspace_lockfile,
        has_workspace,
        is_workspace_project,
        pnpmfiles,
        pnpmfile_checksum,
        network_mode,
        minimum_release_age_override,
        members,
        write_lockfile,
        peer_check,
        peers_unlocked,
        picks,
        placements,
        prog_ref,
        ..
    } = input;

    let project_extensions = ProjectExtensions::load(manifest, settings_ctx, dependency_policy);
    let read_manifest = |path: &Path| aube_manifest::PackageJson::from_path(path).ok();
    let local_project = LocalDriftProject {
        cwd,
        manifest,
        manifests: declared_manifests,
        ws_config,
        dependency_policy,
        read_manifest: &read_manifest,
        plain_ranges: crate::commands::plain_ranges(settings_ctx),
    };
    let config = LockfileConfig {
        package_extensions: project_extensions.as_ref(),
        recorded_extensions: dependency_policy.recorded_extensions.as_ref(),
        pnpmfile_checksum,
        settings: &super::settings::recorded_settings(settings_ctx),
        projects: local_project.projects(),
        member_lockfiles: !shared_workspace_lockfile && has_workspace,
        plain_ranges: crate::commands::plain_ranges(settings_ctx),
        frozen: false,
    };
    let compared = Compared {
        project: &local_project,
        config: &config,
        catalogs: workspace_catalogs,
        is_workspace_project,
        missing_optionals: input.missing_optionals,
    };
    let revalidates = revalidate_release_policy && mode != FrozenMode::Frozen;
    let usable = match lockfile_pre_parse {
        Some((graph, _)) if vetted => Some((Cow::Borrowed(graph), None)),
        Some((graph, kind)) if !lockfile_conflicted && !revalidates => {
            usable_lockfile(graph, *kind, &compared, mode, reuse, read_package).await?
        }
        _ => None,
    };
    let locked = lockfile_pre_parse.map(|(graph, _)| graph);
    let mut locked_gate = LockedGate::start(
        locked_policy,
        cwd,
        settings_ctx,
        network_mode,
        locked,
        |_| None,
    );
    if let Some((graph, _)) = &usable {
        refuse_exotic_subdeps(graph, manifests, dependency_policy, settings_ctx)?;
    }
    if let Some((Cow::Owned(graph), _)) = usable {
        locked_gate.pass(None).await?;
        return finish_lockfile_only(input, graph).await;
    }
    if let Some((_, edited)) = usable {
        locked_gate.pass(None).await?;
        tracing::debug!("--lockfile-only: lockfile already up to date");
        if let Some(p) = prog_ref {
            p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
        }
        if !write_lockfile {
            let lockfile = match edited {
                Some(_) => "lockfile is out of date with package.json, but no package changes",
                None => "lockfile is up to date",
            };
            super::control::output(
                super::InstallOutputLevel::Info,
                None,
                format!(
                    "Dry run: {lockfile}; fetch/link steps were not run and node_modules were not modified"
                ),
            );
            return Ok(());
        }
        if let Some((graph, _)) = lockfile_pre_parse
            && lockfile_enabled
            && !matches!(mode, FrozenMode::Frozen)
            && (shared_workspace_lockfile || !has_workspace)
        {
            super::sync_with_manifests(
                cwd,
                write_kind,
                graph,
                manifests,
                manifest,
                edited.as_ref(),
                network_mode,
            )
            .await?;
        }
        if let Some((locked, _)) = lockfile_pre_parse {
            maybe_cleanup_unused_catalogs(
                cwd,
                settings_ctx,
                manifests,
                workspace_catalogs,
                &locked.catalogs,
            )?;
        }
        super::control::output(
            super::InstallOutputLevel::Info,
            None,
            "Lockfile is up to date, resolution step is skipped",
        );
        return Ok(());
    }
    if let Some(p) = prog_ref {
        p.set_phase("resolving");
    }
    super::control::check_cancelled()?;
    let client =
        std::sync::Arc::new(crate::commands::make_client(cwd).with_network_mode(network_mode));
    let completed = with_later_npm_fields(start.graph, &client, cwd).await?;
    let locked = completed.as_ref().or(start.graph);
    let pnpmfile_paths = pnpmfiles.ordered();
    // `preResolution` already ran in `install::run_inner`, ahead of the
    // `--lockfile-only` short-circuit that reaches this function — and
    // ahead of the up-to-date early return above it, which used to skip
    // the hook entirely.
    super::control::check_cancelled()?;
    let (read_package_host, read_package_forwarders) =
        match crate::pnpmfile::ReadPackageHostChain::spawn(&pnpmfile_paths, cwd)
            .await
            .wrap_err("failed to start pnpmfile readPackage host")?
        {
            Some((h, f)) => (Some(h), f),
            None => (None, Vec::new()),
        };
    let read_package_hook: Option<Box<dyn aube_resolver::ReadPackageHook>> =
        read_package_host.map(|h| Box::new(h) as Box<dyn aube_resolver::ReadPackageHook>);
    let mut resolver = configure_resolver(
        aube_resolver::Resolver::new(client.clone()),
        cwd,
        manifest,
        ResolverConfigInputs {
            settings_ctx,
            workspace_config: ws_config,
            workspace_catalogs,
            minimum_release_age_override,
            // `lockfile=false` collapses to `None` so the resolver
            // doesn't waste a fetch widening a lockfile that will
            // never be written. With lockfiles enabled, a missing
            // With lockfiles enabled, `write_kind` is either the existing
            // format or the configured creation default.
            target_lockfile_kind: lockfile_enabled.then_some(write_kind),
            dependency_policy: dependency_policy.clone(),
            cache_full_packuments: true,
        },
        read_package_hook,
    )?
    .with_locked_reads(start.reads)
    .with_peers_unlocked(peers_unlocked)
    .with_picks(picks.clone());
    let mut graph = if has_workspace {
        resolver.resolve_workspace(manifests, locked, members).await
    } else {
        resolver.resolve(manifest, locked).await
    }
    .map_err(miette::Report::new)
    .wrap_err("failed to resolve dependencies")?;
    crate::commands::member_links::assert_members_linked(
        cwd, write_kind, manifests, &graph, locked, picks,
    );
    let (mut manifest, mut manifests) = (manifest.clone(), manifests.to_vec());
    crate::commands::add::save_settled_ranges(
        cwd,
        picks,
        placements,
        &mut graph,
        &mut manifest,
        &mut manifests,
        &mut BTreeMap::new(),
    )?;
    let (manifest, manifests) = (&manifest, &*manifests);
    input = LockfileOnlyInput {
        manifest,
        manifests,
        ..input
    };
    drop(resolver);
    // Drain the readPackage stderr forwarders so every `ctx.log`
    // record they captured during resolve flushes to stdout before
    // afterAllResolved emits its own pnpm:hook records — keeps
    // resolve-time logs strictly ahead of post-resolve logs in the
    // ndjson stream.
    crate::pnpmfile::ReadPackageHostChain::drain_forwarders(read_package_forwarders).await;
    crate::pnpmfile::run_after_all_resolved_chain(&pnpmfile_paths, cwd, manifest, &mut graph)
        .await?;
    // Same metadata carry-over as the main install branch: a rewrite must not
    // drop what the prior lockfile recorded and a packument does not repeat.
    if let Some((prior, _)) = lockfile_pre_parse {
        graph.overlay_metadata_from(completed.as_ref().unwrap_or(prior));
    }
    locked_gate.pass(Some(&graph)).await?;
    // Same patch-config recording as the main install branch — keeps
    // `--lockfile-only` output byte-identical to a full install's.
    crate::patches::record_patches_on_graph(cwd, &mut graph, write_kind)?;
    // Same tarball-URL population pass as the main fetch branch —
    // keeps `--lockfile-only` and regular installs byte-identical.
    // Reuses the resolver's `client` (already built above) to avoid
    // re-walking `.npmrc` and rebuilding the rustls client just to
    // construct registry URLs.
    if lockfile_include_tarball_url {
        crate::commands::record_tarball_urls(&client, &mut graph);
    }
    if matches!(write_kind, LockfileKind::Pnpm) {
        graph.patched_dependencies = crate::patches::read_patched_dependencies(cwd)?;
    }
    if write_kind.is_npm() && write_lockfile {
        let left = locked.map(super::bundles::without_their_bundles);
        super::bundles::fetch_and_record_bundled_packages(
            &mut graph,
            &left.unwrap_or_default(),
            cwd,
            settings_ctx,
            client.clone(),
        )
        .await;
    }
    // Same runtime-pin recording as the main install path.
    crate::runtime::refresh_lockfile_pin(
        &mut graph,
        manifest,
        crate::runtime::RuntimeSettings::from_ctx(settings_ctx),
        write_kind,
    )
    .await?;
    // Mirror the streaming path: stamp pnpm's config checksums (pnpm-lock
    // only) before the graph hits disk so `--lockfile-only` and a regular
    // install stay byte-identical.
    stamp_pnpm_config_checksums(&mut graph, write_kind, manifest, settings_ctx, pnpmfiles).await?;
    let unmet_peers = super::check_resolved_peers(settings_ctx, manifest, &graph, peer_check)?;
    finish_lockfile_only(input, graph).await?;
    unmet_peers
}

/// Write the lockfile that a run without a link ends with, or say what it would be.
async fn finish_lockfile_only(
    input: LockfileOnlyInput<'_>,
    mut graph: LockfileGraph,
) -> miette::Result<()> {
    let LockfileOnlyInput {
        cwd,
        manifest,
        manifests,
        per_project_write_selection,
        workspace_catalogs,
        settings_ctx,
        write_kind,
        shared_workspace_lockfile,
        has_workspace,
        network_mode,
        write_lockfile,
        rewrite_lockfile,
        prog_ref,
        ..
    } = input;
    // Annotate the resolved graph with pnpm-parity snapshot metadata
    // (`optional: true`, `transitivePeerDependencies`) so `--lockfile-only`
    // output stays byte-identical to a regular install.
    crate::commands::prepare_resolved_graph_for_lockfile_write(&mut graph);
    if !write_lockfile {
        if let Some(p) = prog_ref {
            p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
        }
        super::control::output(
            super::InstallOutputLevel::Info,
            None,
            format!(
                "Dry run: resolved {} package(s); lockfile and node_modules were not modified",
                graph.packages.len()
            ),
        );
        return Ok(());
    }
    // Same `time:`-persistence gate as the regular install write path:
    // pnpm writes a top-level `time:` block only under time-based mode,
    // so a Highest-mode `--lockfile-only` run stays `time:`-free even
    // with `minimumReleaseAge` keeping publish times in memory.
    let persist_times = super::settings::resolve_resolution_mode(settings_ctx)
        == aube_resolver::ResolutionMode::TimeBased;
    let write_graph = lockfile_graph_for_write(&graph, persist_times);
    write_one(
        &write_graph,
        manifest,
        manifests,
        cwd,
        write_kind,
        shared_workspace_lockfile,
        has_workspace,
        per_project_write_selection,
        rewrite_lockfile,
    )?;
    if matches!(write_kind, LockfileKind::Pnpm) && (shared_workspace_lockfile || !has_workspace) {
        super::sync_package_manager_pin(cwd, network_mode).await;
    }
    // Prune unused catalog entries *after* the lockfile hits disk —
    // same ordering as the main install path below, so a
    // workspace-yaml write error can't block the command's
    // primary output.
    maybe_cleanup_unused_catalogs(
        cwd,
        settings_ctx,
        manifests,
        workspace_catalogs,
        &graph.catalogs,
    )?;
    if let Some(p) = prog_ref {
        p.finish(true, crate::progress::TtyFinishBehavior::Preserve);
    }
    super::control::output(
        super::InstallOutputLevel::Info,
        None,
        format!(
            "Lockfile written ({} packages); skipped node_modules linking",
            graph.packages.len()
        ),
    );
    Ok(())
}

pub(super) struct SelectLockfileInput<'a> {
    pub lockfile_enabled: bool,
    pub mode: FrozenMode,
    pub reuse: Reuse,
    pub cwd: &'a Path,
    pub manifest: &'a aube_manifest::PackageJson,
    pub parse_options: aube_lockfile::ParseOptions,
    /// The projects after [`aube_resolver::rewrite_projects`], as the lockfile records
    /// them.
    pub manifests: &'a [(String, aube_manifest::PackageJson)],
    /// See [`crate::pnpmfile::ReadPackage`].
    pub read_package: Option<&'a mut Box<dyn ReadPackageHook>>,
    pub ws_config: &'a aube_manifest::workspace::WorkspaceConfig,
    pub workspace_catalogs: &'a crate::commands::CatalogMap,
    pub is_workspace_project: bool,
    /// The format a project without a lockfile gets.
    pub write_kind: LockfileKind,
    pub lockfile_pre_parse: Option<&'a (LockfileGraph, LockfileKind)>,
    /// See [`PreParsedLockfile::conflicted`].
    pub lockfile_conflicted: bool,
    pub revalidate_release_policy: bool,
    pub project_extensions: Option<&'a ProjectExtensions<'a>>,
    /// The `pnpmfileChecksum` the project's pnpmfiles give now, compared
    /// against a pnpm lockfile's recorded one.
    pub pnpmfile_checksum: &'a crate::pnpmfile::LockfileChecksum,
    pub dependency_policy: &'a aube_resolver::DependencyPolicy,
    /// Fold each workspace member's own lockfile into the parsed graph
    /// (`sharedWorkspaceLockfile=false`).
    pub member_lockfiles: bool,
    /// The part of a graph this install links: `--prod`, `--dev`, `--filter`
    /// and a root-only workspace install leave something out, and so does the
    /// platform.
    pub install_selection: &'a InstallSelection<'a>,
    pub allowed_sources: aube_util::AllowedSources,
    /// Whether a frozen install needs a lockfile: it does under `--frozen-lockfile`
    /// or `ci`, and not where frozen is only the default in CI.
    pub strict_no_lockfile: bool,
    /// See [`LocalDriftProject::read_manifest`].
    pub read_manifest: &'a (dyn Fn(&Path) -> Option<aube_manifest::PackageJson> + Sync),
    pub recorded_settings: &'a aube_lockfile::LockfileSettings,
    pub missing_optionals: &'a MissingOptionals<'a>,
}

/// See [`SelectLockfileInput::install_selection`].
pub(super) type InstallSelection<'a> =
    dyn Fn(&LockfileGraph) -> miette::Result<LockfileGraph> + Sync + 'a;

/// The project's own `packageExtensions`, without the bundled databases, whose
/// entries change with the release and are no edit of the project's.
pub(super) struct ProjectExtensions<'a> {
    checksum: Option<aube_lockfile::pnpm::RecordedHash>,
    entries: Vec<&'a aube_resolver::PackageExtension>,
}

impl<'a> ProjectExtensions<'a> {
    /// `None` when the embedder doesn't hold a lockfile to them. The checksum is over
    /// the same object the write path stamps, so a lockfile this install writes
    /// reads back fresh.
    pub(super) fn load(
        manifest: &aube_manifest::PackageJson,
        settings_ctx: &aube_settings::ResolveCtx<'_>,
        policy: &'a aube_resolver::DependencyPolicy,
    ) -> Option<Self> {
        if !aube_util::engine_context().enforce_package_extensions_checksum {
            return None;
        }
        let own = super::settings::effective_package_extensions(manifest, settings_ctx);
        let is_own = |it: &&aube_resolver::PackageExtension| {
            it.reach == aube_resolver::ExtensionReach::Projects
        };
        let entries = policy.package_extensions.iter().filter(is_own);
        Some(Self {
            checksum: aube_lockfile::pnpm::package_extensions_checksum(&own),
            entries: entries.collect(),
        })
    }

    /// Whether they changed since the lockfile was written. Only the pnpm format
    /// records a checksum to tell by, so the others are asked for what each
    /// extension adds. One that was removed doesn't show there.
    fn drift(&self, graph: &LockfileGraph, kind: LockfileKind) -> DriftStatus {
        if matches!(kind, LockfileKind::Aube | LockfileKind::Pnpm) {
            return graph.check_package_extensions_drift(self.checksum.as_ref());
        }
        match aube_resolver::unapplied_extension(graph, self.entries.iter().copied()) {
            Some(selector) => DriftStatus::Stale {
                reason: format!("packageExtensions adds to {selector}"),
            },
            None => DriftStatus::Fresh,
        }
    }
}

/// The config a lockfile records beside its graph, as the project gives it now.
struct LockfileConfig<'a> {
    package_extensions: Option<&'a ProjectExtensions<'a>>,
    /// The ones npm and Bun record.
    recorded_extensions: Option<&'a aube_resolver::RecordedExtensions>,
    pnpmfile_checksum: &'a crate::pnpmfile::LockfileChecksum,
    settings: &'a aube_lockfile::LockfileSettings,
    projects: aube_lockfile::Projects<'a>,
    /// See [`SelectLockfileInput::member_lockfiles`].
    member_lockfiles: bool,
    /// Which projects a plain range links.
    plain_ranges: aube_util::pkg::PlainRanges,
    /// A frozen install goes on installing a lockfile from before this tool
    /// recorded what [`peers_drift`] compares, and the projects' own fields.
    frozen: bool,
}

/// A lockfile-recorded setting that changed since the lockfile was written.
struct ConfigDrift {
    what: &'static str,
    reason: String,
    /// All that changed is what the lockfile copies from the projects' `package.json`.
    only_fields: bool,
}

/// pnpm's `getOutdatedLockfileSetting` for the settings nub records: the patch
/// configuration, `packageExtensionsChecksum` and `pnpmfileChecksum`. Every
/// reuse gate (frozen, prefer-frozen, `--lockfile-only`) asks this one
/// function, so a recorded setting cannot be compared on one path and missed
/// on another, which is how a changed pnpmfile once installed the old graph.
fn lockfile_config_drift(
    cwd: &Path,
    graph: &LockfileGraph,
    kind: LockfileKind,
    config: &LockfileConfig<'_>,
) -> miette::Result<Option<ConfigDrift>> {
    let patches = crate::patches::patch_drift(cwd, graph, kind, config.frozen)?;
    if let Some(reason) = stale(patches) {
        return Ok(Some(ConfigDrift {
            what: "patch configuration",
            reason,
            only_fields: false,
        }));
    }
    let recorded_extensions = config.recorded_extensions;
    if let Some(reason) = config
        .package_extensions
        .and_then(|extensions| stale(extensions.drift(graph, kind)))
        .or_else(|| recorded_extensions?.drift(graph, kind, config.frozen))
    {
        return Ok(Some(ConfigDrift {
            what: "packageExtensions configuration",
            reason,
            only_fields: false,
        }));
    }
    if let Some(reason) = stale(pnpmfile_drift(graph, kind, config.pnpmfile_checksum)) {
        return Ok(Some(ConfigDrift {
            what: "pnpmfile",
            reason,
            only_fields: false,
        }));
    }
    let (projects, frozen) = (config.projects, config.frozen);
    // A project that declares nothing gets no lockfile of its own, and Nub writes no
    // `yarn.lock`.
    let lists_all =
        !config.member_lockfiles && !matches!(kind, LockfileKind::Yarn | LockfileKind::YarnBerry);
    // What Bun left out can stay out until there is something to install for it.
    let manifests = less_left_out(graph, projects.manifests);
    let unlisted = (!frozen && lists_all).then(|| graph.unlisted_project(&manifests));
    if let Some(importer) = unlisted.flatten() {
        return Ok(Some(ConfigDrift {
            what: "package.json",
            reason: format!("{importer} is in the workspace but not in the lockfile"),
            only_fields: false,
        }));
    }
    let mut manifests = projects.manifests.iter();
    let root = manifests.find(|(path, _)| !frozen && kind.is_npm() && path == ".");
    if let Some(reason) = root.and_then(|(_, root)| stale(graph.check_root_link(root))) {
        return Ok(Some(ConfigDrift {
            what: "package.json",
            reason,
            only_fields: false,
        }));
    }
    if !frozen
        && kind == LockfileKind::Pnpm
        && aube_util::engine_context().pnpm_9_checksums
        && graph.has_pnpm_10_checksums()
    {
        return Ok(Some(ConfigDrift {
            what: "checksums",
            reason: "pnpm 9 refuses the ones that an earlier version wrote".to_string(),
            only_fields: false,
        }));
    }
    let peers = (!frozen).then(|| peers_drift(graph, kind, config.settings, projects.manifests));
    if let Some(reason) = peers.flatten() {
        return Ok(Some(ConfigDrift {
            what: "peer settings",
            reason,
            only_fields: false,
        }));
    }
    // The last one, as an install can write these without a resolve.
    let fields = stale(graph.check_projects_drift(kind, projects, frozen));
    Ok(fields.map(|reason| ConfigDrift {
        what: "package.json",
        reason,
        only_fields: true,
    }))
}

/// Drift in what decides the peers a pnpm-format lockfile lists and how it names
/// them: the settings in its header, and the optional peers of each project.
/// pnpm's frozen install refuses a lockfile where either is off.
fn peers_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    settings: &aube_lockfile::LockfileSettings,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> Option<String> {
    if !kind.records_peer_contexts() {
        return None;
    }
    let recorded = |settings: &aube_lockfile::LockfileSettings| {
        (
            settings.auto_install_peers,
            settings.exclude_links_from_lockfile,
            settings.dedupe_peers,
            settings.add_missing_peer_types,
            settings.peers_suffix_max_length,
            settings.inject_workspace_packages,
        )
    };
    // Lines the project no longer asks for say nothing false.
    let resolution =
        settings.resolution.is_some() && graph.settings.resolution != settings.resolution;
    if resolution || recorded(&graph.settings) != recorded(settings) {
        return Some("the settings in the lockfile's header changed".to_string());
    }
    // A removal, a hook or a link that isn't written can each account for a
    // peer without a row.
    if !kind.records_optional_importer_peers()
        || !settings.auto_install_peers
        || settings.exclude_links_from_lockfile
        || graph.pnpmfile_checksum.is_some()
        || graph.overrides.values().any(|value| value == "-")
    {
        return None;
    }
    manifests.iter().find_map(|(importer, manifest)| {
        let rows = graph.importers.get(importer)?;
        let missing = manifest
            .peer_dependencies
            .keys()
            .find(|name| rows.iter().all(|row| row.name != **name))?;
        Some(format!("{importer}: no entry for its peer {missing}"))
    })
}

/// pnpmfile drift. Only a pnpm lockfile records `pnpmfileChecksum`.
fn pnpmfile_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    expected: &crate::pnpmfile::LockfileChecksum,
) -> DriftStatus {
    match expected {
        crate::pnpmfile::LockfileChecksum::Expected(checksum) if kind == LockfileKind::Pnpm => {
            graph.check_pnpmfile_drift(checksum.as_ref())
        }
        _ => DriftStatus::Fresh,
    }
}

/// Drift between the registry a dependency names and the one its locked package
/// is taken from: see [`aube_resolver::misplaced_packages`]. The lockfile's specifier
/// reads the same for both. So it does for an [`UnlinkedMember`], and for a peer that npm
/// doesn't find where it is.
fn misplaced_package_drift(
    cwd: &Path,
    lockfile: &Path,
    manifest: &aube_manifest::PackageJson,
    graph: &LockfileGraph,
    kind: LockfileKind,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> miette::Result<DriftStatus> {
    let replaced = replaced_members(cwd, graph, kind, manifests)?;
    let mut members = graph.unlinked_members.iter().chain(replaced.keys());
    if let Some(member) = members.next() {
        return Ok(DriftStatus::Stale {
            reason: format!("{} is not linked to {}", member.name, member.dir),
        });
    }
    if let Some(peer) = aube_lockfile::npm::misplaced_peer(lockfile, graph, manifest) {
        return Ok(DriftStatus::Stale {
            reason: format!("{peer} is below the package that has it as a peer"),
        });
    }
    let registries = &aube_util::engine_context().named_registries;
    if let Some(locked) = graph.undeclared_packages(registries).next() {
        return Ok(DriftStatus::Stale {
            reason: format!(
                "{} is from a registry that the project doesn't declare",
                aube_lockfile::locked_key(&locked.dep_path)
            ),
        });
    }
    Ok(
        match crate::commands::misplaced_packages(cwd, graph).first() {
            Some(it) => DriftStatus::Stale {
                reason: format!(
                    "{} is not from {}, which {} asks for it",
                    aube_lockfile::locked_key(&it.locked.dep_path),
                    aube_util::url::redact_url(&it.registry.url),
                    it.specifier
                ),
            },
            None => DriftStatus::Fresh,
        },
    )
}

/// The workspace members that a lockfile has a registry's package for, each with the projects
/// that would get it.
pub(crate) type ReplacedMembers = BTreeMap<UnlinkedMember, BTreeSet<String>>;

/// Where an npm, Bun, or Nub lockfile has a registry's package although the range of the
/// project takes a workspace member. Nub before 0.11.9 could write one. npm's and Bun's
/// frozen installs refuse it, and Nub's own does because the next plain install would link
/// the member.
///
/// npm's goes by the link that each member has at the top of the lockfile. With that in
/// place it takes a registry's package below, because the member can have come into the
/// range later. The others go by the range.
///
/// A project's peers don't count: Bun doesn't compare them, and Nub 0.11.9 locked the
/// registry's package for one.
pub(crate) fn replaced_members(
    root: &Path,
    graph: &LockfileGraph,
    kind: LockfileKind,
    manifests: &[(String, aube_manifest::PackageJson)],
) -> miette::Result<ReplacedMembers> {
    let mut replaced = ReplacedMembers::new();
    if !links_every_member(kind) {
        return Ok(replaced);
    }
    let link = |dep: &DirectDep| {
        let link = graph.packages.get(&dep.dep_path)?.local_source.as_ref()?;
        matches!(link, LocalSource::Link(_))
            .then(|| aube_util::path::normalize_dep_path(&link.path_posix()))
    };
    let mut linked = BTreeSet::from([".".to_string()]);
    if kind.is_npm() {
        // The root has what is at the top.
        let top = graph.importers.get(".").into_iter().flatten();
        linked.extend(top.filter_map(link));
        if manifests.iter().all(|(dir, _)| linked.contains(dir)) {
            return Ok(replaced);
        }
    }
    let linking = crate::commands::workspace_linking(root, Path::new("."))?;
    let projects: Vec<_> = manifests
        .iter()
        .map(|(dir, manifest)| (Path::new(dir), manifest))
        .collect();
    let siblings = aube_workspace::graph::Siblings::new(&projects, &linking);
    let no_ignored = BTreeSet::new();
    for (importer, manifest) in manifests {
        let precedence = SectionPrecedence::of(kind).for_importer(importer);
        for declared in declared_dependencies(manifest, &no_ignored, precedence, |_| false) {
            let (name, spec) = (declared.name, declared.range);
            let Some(member) = siblings.resolve(Path::new(importer), manifest, name, spec) else {
                continue;
            };
            let (dir, _) = &manifests[member];
            let mut rows = graph.importers.get(importer).into_iter().flatten();
            let row = rows.find(|row| row.name == *name);
            if let Some(locked) = row.and_then(|row| graph.packages.get(&row.dep_path))
                && locked.local_source.is_none()
                && !linked.contains(dir)
            {
                let member = UnlinkedMember {
                    name: locked.registry_name().to_string(),
                    version: locked.version.clone(),
                    dir: dir.clone(),
                };
                let projects = replaced.entry(member).or_default();
                projects.insert(importer.clone());
            }
        }
    }
    Ok(replaced)
}

/// [`replaced_members`] for a command that has not read the projects.
pub(crate) fn read_replaced_members(
    root: &Path,
    graph: &LockfileGraph,
    kind: LockfileKind,
) -> miette::Result<ReplacedMembers> {
    if !links_every_member(kind) {
        return Ok(ReplacedMembers::new());
    }
    replaced_members(root, graph, kind, &read_projects(root))
}

/// The projects of the workspace at `root`, itself included, for a command that has not
/// read them.
fn read_projects(root: &Path) -> Vec<(String, aube_manifest::PackageJson)> {
    let members = aube_workspace::find_workspace_packages(root).unwrap_or_default();
    let dirs = members.into_iter().chain([root.to_path_buf()]);
    let manifests: BTreeMap<_, _> = dirs
        .filter_map(|dir| {
            let importer = crate::commands::workspace_importer_path(root, &dir).ok()?;
            let manifest = aube_manifest::PackageJson::from_path(&dir.join("package.json"));
            Some((importer, manifest.ok()?))
        })
        .collect();
    manifests.into_iter().collect()
}

/// [`LockfileGraph::adapt_projects`] for the lockfile in `dir`, a project of the workspace
/// at `root`, once the settings of the package manager it has now are in place.
pub fn adapt_projects(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    root: &Path,
    dir: &Path,
) -> miette::Result<bool> {
    let own = super::workspace::into_workspace_frame(graph, root, dir)?;
    let changed = graph.adapt_projects(&read_projects(root), kind);
    super::workspace::into_project_frame(graph, root, &own);
    Ok(changed)
}

/// Give the checksums in `graph`, read from a lockfile that goes over from another package
/// manager, the form of the one that the project at `root` has now. `true` if one changed.
/// One of something else stays, so a frozen install still refuses it.
pub fn adapt_checksums(graph: &mut LockfileGraph, root: &Path) -> miette::Result<bool> {
    let manifest = aube_manifest::PackageJson::from_path(&root.join("package.json"))
        .map_err(miette::Report::new)?;
    let extensions = crate::commands::with_settings_ctx(root, |ctx| {
        super::settings::effective_package_extensions(&manifest, ctx)
    });
    let extensions = aube_lockfile::pnpm::package_extensions_checksum(&extensions);
    // A patch that can't be read is the next install's error.
    let (_, patches) = crate::patches::effective_patch_config(root).unwrap_or_default();
    let recorded_patches = graph.patched_dependency_hashes.iter_mut();
    let recorded = recorded_patches
        .map(|(key, recorded)| (recorded, patches.get(key)))
        .chain((graph.package_extensions_checksum.iter_mut()).map(|it| (it, extensions.as_ref())));
    let mut changed = false;
    for (recorded, own) in recorded {
        if let Some(own) = own
            && own.is_either(recorded)
            && own.written() != recorded.as_str()
        {
            *recorded = own.written().to_string();
            changed = true;
        }
    }
    Ok(changed)
}

fn links_every_member(kind: LockfileKind) -> bool {
    kind.is_npm() || matches!(kind, LockfileKind::Bun | LockfileKind::Aube)
}

/// Refuse to go by a `kind` lockfile that has [`replaced_members`].
fn refuse_replaced_members(kind: LockfileKind, replaced: &ReplacedMembers) -> miette::Result<()> {
    let Some(UnlinkedMember { name, version, dir }) = replaced.keys().next() else {
        return Ok(());
    };
    Err(miette!(
        code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
        "{} has {name}@{version} from the registry where the project uses its own package in {dir}\n\
         help: run `{}` and commit the lockfile",
        kind.filename(),
        aube_util::cmd("install")
    ))
}

/// Get the graph of the `kind` lockfile at `root` ready for another format. The settings of
/// the package manager that the project leaves decide on it, so they have to be in place still.
///
/// Refuses one that has [`replaced_members`], because another format would hide them. npm and
/// Bun install from a lockfile whose ranges are older than the manifests', as long as its
/// versions fit. pnpm compares the text, so the graph gets the ranges of today.
pub fn prepare_to_convert(
    root: &Path,
    graph: &mut LockfileGraph,
    kind: LockfileKind,
) -> miette::Result<()> {
    refuse_replaced_members(kind, &read_replaced_members(root, graph, kind)?)?;
    let is_read_from_there =
        aube_lockfile::lockfile_to_read(root).is_some_and(|(_, read)| read == kind);
    if !goes_by_versions(kind) || !is_read_from_there {
        return Ok(());
    }
    let read = |path: &Path| aube_manifest::PackageJson::from_path(path).ok();
    let members = aube_workspace::find_workspace_packages(root).unwrap_or_default();
    let own = read(&root.join("package.json"));
    let (Some(manifest), Ok(mut manifests)) =
        (own, crate::commands::member_manifests(root, &members))
    else {
        return Ok(());
    };
    manifests.insert(0, (".".to_string(), manifest.clone()));
    let manifests = less_left_out(graph, &manifests);
    let projects = aube_lockfile::Projects {
        root,
        manifests: &manifests,
        read: &read,
    };
    let (ws_config, _) = aube_manifest::workspace::load_both(root).map_err(miette::Report::new)?;
    let catalogs = &crate::commands::discover_catalogs(root)?;
    let is_workspace = !members.is_empty();
    let drift = declarations_drift(
        graph,
        kind,
        projects,
        &manifest,
        &ws_config,
        catalogs,
        is_workspace,
    );
    if let DriftStatus::Stale { reason } = drift
        && let Ok(bound) = bind_to_manifests(
            graph, kind, projects, &manifest, &ws_config, catalogs, reason,
        )?
    {
        *graph = bound;
    }
    Ok(())
}

/// Whether the package manager of a `kind` lockfile installs from one whose ranges are older
/// than the manifests', as long as its versions fit. The others compare the text of each.
fn goes_by_versions(kind: LockfileKind) -> bool {
    kind.is_npm() || kind == LockfileKind::Bun
}

/// Whether `graph` has what the projects declare as their manifests have it now.
fn declarations_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    projects: aube_lockfile::Projects<'_>,
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    catalogs: &crate::commands::CatalogMap,
    is_workspace_project: bool,
) -> DriftStatus {
    let drift = graph.check_drift_workspace_for_kind(
        projects,
        &ws_config.overrides,
        &ws_config.ignored_optional_dependencies,
        catalogs,
        is_workspace_project,
        kind,
    );
    if !kind.is_npm() || !matches!(drift, DriftStatus::Fresh) {
        return drift;
    }
    graph.check_file_link_drift(
        projects,
        manifest,
        &ws_config.overrides,
        &Default::default(),
    )
}

/// `graph` with each declaration of the manifests bound to the package that npm or Bun
/// installs for it from the lockfile, which has older ones. `Err` tells why it wouldn't, which
/// is `reason` for the package managers that compare the text.
fn bind_to_manifests(
    graph: &LockfileGraph,
    kind: LockfileKind,
    projects: aube_lockfile::Projects<'_>,
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    catalogs: &crate::commands::CatalogMap,
    reason: String,
) -> miette::Result<Result<LockfileGraph, String>> {
    if !goes_by_versions(kind) {
        return Ok(Err(reason));
    }
    let linked = match kind.is_npm() {
        true => aube_lockfile::linked_directories(projects, aube_lockfile::SectionPrecedence::Npm),
        false => Vec::new(),
    };
    let (root, manifests) = (projects.root, projects.manifests);
    let bound =
        aube_lockfile::parse_lockfile_for_projects(root, manifest, manifests, &linked, graph)
            .map_err(miette::Report::new)
            .wrap_err("failed to parse lockfile")?;
    let Some(mut bound) = bound else {
        return Ok(Err(reason));
    };
    let overrides = &ws_config.overrides;
    let drift = bound.check_declared(graph, projects, &linked, overrides, catalogs, kind);
    if let DriftStatus::Stale { reason } = drift {
        return Ok(Err(reason));
    }
    bound.retain_reached();
    Ok(Ok(bound))
}

/// The [`replaced_members`] of a `kind` lockfile that comes from another package manager,
/// which rightly kept the registry's package. The next install links them.
pub fn members_to_link(
    root: &Path,
    graph: &LockfileGraph,
    kind: LockfileKind,
) -> miette::Result<Vec<UnlinkedMember>> {
    Ok(read_replaced_members(root, graph, kind)?
        .into_keys()
        .collect())
}

/// Name the [`replaced_members`] of the `kind` lockfile that is written again.
pub(crate) fn warn_replaced_members(kind: LockfileKind, replaced: &ReplacedMembers) {
    for UnlinkedMember { name, version, dir } in replaced.keys() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY,
            "{} had {name}@{version} from the registry where the project uses its own package in {dir}: linked that one",
            kind.filename(),
        );
    }
}

/// Refuse a lockfile that an install takes as it is for what `blockExoticSubdeps` keeps a
/// resolve from writing, where the project's pnpm does.
pub(super) fn refuse_exotic_subdeps(
    graph: &LockfileGraph,
    manifests: &[(String, aube_manifest::PackageJson)],
    policy: &aube_resolver::DependencyPolicy,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
) -> miette::Result<()> {
    if policy.block_exotic_subdeps && aube_util::engine_context().checks_locked_subdependencies() {
        let trusted = aube_settings::resolved::trust_lockfile(settings_ctx);
        let extensions = &policy.package_extensions;
        aube_resolver::refuse_locked_exotic_subdeps(graph, manifests, extensions, trusted)?;
    }
    Ok(())
}

/// Name the workspace members that this install links and that a registry's package
/// stood for: in `installed`, or in the npm lockfile, which a frozen install keeps.
pub(super) fn warn_unlinked_members(
    installed: &BTreeSet<UnlinkedMember>,
    lockfile: Option<(&LockfileGraph, LockfileKind)>,
    frozen: bool,
) {
    let none = BTreeSet::new();
    let (locked, lockfile) = match lockfile {
        Some((graph, kind)) => (&graph.unlinked_members, kind.filename()),
        None => (&none, ""),
    };
    for member in installed.union(locked) {
        let UnlinkedMember { name, version, dir } = member;
        let place = if installed.contains(member) {
            "node_modules"
        } else {
            lockfile
        };
        let hint = if frozen && locked.contains(member) {
            format!(
                ". Run `{}` to correct {lockfile}",
                aube_util::cmd("install")
            )
        } else {
            String::new()
        };
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PACKAGE_FROM_WRONG_REGISTRY,
            "{name}@{version} is the workspace member {dir}, but {place} had a registry's package for it: linked the member{hint}",
        );
    }
}

/// The project inputs [`local_package_drift`] reads beside the lockfile.
#[derive(Clone, Copy)]
struct LocalDriftProject<'a> {
    cwd: &'a Path,
    manifest: &'a aube_manifest::PackageJson,
    manifests: &'a [(String, aube_manifest::PackageJson)],
    ws_config: &'a aube_manifest::workspace::WorkspaceConfig,
    dependency_policy: &'a aube_resolver::DependencyPolicy,
    /// Reads the `package.json` of each directory the projects link, so the
    /// install can record what it compared.
    read_manifest: &'a (dyn Fn(&Path) -> Option<aube_manifest::PackageJson> + Sync),
    plain_ranges: PlainRanges,
}

impl<'a> LocalDriftProject<'a> {
    fn projects(&self) -> aube_lockfile::Projects<'a> {
        aube_lockfile::Projects {
            root: self.cwd,
            manifests: self.manifests,
            read: self.read_manifest,
        }
    }
}

/// How npm's lockfile differs from what is asked for, under the overrides in effect. Every
/// other format records its overrides.
fn unasked_npm_dependency(
    graph: &LockfileGraph,
    kind: LockfileKind,
    projects: aube_lockfile::Projects<'_>,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
) -> Option<aube_resolver::Unasked> {
    let selection = aube_util::engine_context().override_selections[0];
    let unasked = || {
        let overrides = &ws_config.overrides;
        aube_resolver::unasked_dependency(graph, projects, overrides, selection)
    };
    kind.is_npm().then(unasked).flatten()
}

/// The local packages of a lockfile as they are on disk, read once for every verdict an
/// install draws about them.
struct LocalPackages {
    archives: aube_resolver::LocalArchives,
    /// Of the kinds of lockfile [`local_package_drift`] compares manifests for.
    manifests: aube_resolver::LocalManifests,
}

impl LocalPackages {
    async fn read(
        graph: &LockfileGraph,
        kind: LockfileKind,
        project: &LocalDriftProject<'_>,
        hook: Option<&mut Box<dyn ReadPackageHook>>,
    ) -> miette::Result<Self> {
        let policy = project.dependency_policy;
        let mut projects = BTreeMap::new();
        for (importer, manifest) in project.manifests {
            let published = aube_lockfile::pnpm::linked_dir(importer, manifest);
            projects.insert(published, importer.as_str());
            projects.insert(importer.clone(), importer.as_str());
        }
        let cwd = project.cwd;
        let packages = match kind {
            _ if !compares_local_manifests(kind) => Vec::new(),
            LockfileKind::Bun => folders_of_projects(graph).collect(),
            _ => graph.packages.values().collect(),
        };
        let manifests = aube_resolver::LocalManifests::read(packages, cwd, &projects, policy, hook)
            .await
            .map_err(miette::Report::new)?;
        Ok(Self {
            archives: aube_resolver::LocalArchives::read(graph, cwd),
            manifests,
        })
    }
}

fn compares_local_manifests(kind: LockfileKind) -> bool {
    match kind {
        LockfileKind::Yarn | LockfileKind::YarnBerry => false,
        LockfileKind::Bun => aube_util::engine_context().bun_compares_folders,
        _ => true,
    }
}

/// The `file:` folders that a project depends on. Bun reads these again on a plain install,
/// but not a folder that only another package depends on.
fn folders_of_projects(
    graph: &LockfileGraph,
) -> impl Iterator<Item = &aube_lockfile::LockedPackage> {
    let of_projects = graph.importers.values().flatten();
    let locked = of_projects.filter_map(|dep| graph.packages.get(&dep.dep_path));
    locked.filter(|pkg| matches!(pkg.local_source, Some(LocalSource::Directory(_))))
}

/// Drift between a local package on disk and its locked entry. The importer
/// comparison sees only the specifier, which reads the same after the package
/// behind it changes.
///
/// A workspace project is first held against the dependencies on it, by what
/// [`link_checks`] says of its package manager.
///
/// Manifests are compared for the pnpm format (`pnpm-lock.yaml` and
/// `nub.lock`), because a re-resolve can answer drift there, and for
/// `package-lock.json`, where npm links a `file:` directory and records its
/// sections under its path, so each directory inside the project is compared
/// as an importer of its own, and an install that may rewrite it compares every
/// declaration the projects make. A rebuilt tarball is caught for these and for
/// `bun.lock`, whose checksum bun itself enforces. Of the manifests, bun compares
/// those of the `file:` folders that a project depends on, from 1.4.4 on and only in
/// a plain install. The peers of the workspace's own projects are recorded anew in a
/// plain install too, and taken from their manifests in a frozen one. nub does not
/// write `yarn.lock`, so only a frozen install asks there. `frozen` is the part of
/// the graph a `--frozen-lockfile` install links, or `None` for one that may
/// rewrite the lockfile.
fn local_package_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    project: &LocalDriftProject<'_>,
    packages: &LocalPackages,
    frozen: Option<&LockfileGraph>,
) -> DriftStatus {
    let LocalDriftProject {
        cwd,
        manifest,
        manifests,
        ws_config,
        plain_ranges,
        ..
    } = *project;
    let npm = kind.is_npm();
    let yarn = matches!(kind, LockfileKind::Yarn | LockfileKind::YarnBerry);
    if (frozen.is_some() || !yarn)
        && let Some(reason) = packages.archives.drift(frozen)
    {
        return DriftStatus::Stale { reason };
    }
    // Versions up to 0.11.8 recorded the root project's absolute paths as they are,
    // which pnpm 11 refuses under `--frozen-lockfile`.
    let has_moved = |local: &LocalSource| {
        local.path().is_some_and(Path::has_root) && local.rebase(cwd, cwd) != *local
    };
    if frozen.is_none()
        && let Some(local) = (graph.packages.values())
            .filter_map(|pkg| pkg.local_source.as_ref())
            .find(|local| has_moved(local))
    {
        let reason = format!("{} is recorded at an absolute path", local.specifier());
        return DriftStatus::Stale { reason };
    }
    let overrides = overrides_that_apply(manifest, ws_config, graph);
    let ctx = aube_util::engine_context();
    let checks = link_checks(&ctx, kind, plain_ranges, frozen.is_some());
    if let stale @ DriftStatus::Stale { .. } =
        graph.check_project_links(project.projects(), &overrides, checks)
    {
        return stale;
    }
    if npm && let stale @ DriftStatus::Stale { .. } = graph.check_npm_folders(project.projects()) {
        return stale;
    }
    if !compares_local_manifests(kind) || frozen.is_some() && frozen_accepts_local_drift(kind) {
        return DriftStatus::Fresh;
    }
    // A frozen install has compared what those directories install instead.
    if npm
        && frozen.is_none()
        && let stale @ DriftStatus::Stale { .. } = graph.check_file_link_drift(
            project.projects(),
            manifest,
            &ws_config.overrides,
            &Default::default(),
        )
    {
        return stale;
    }
    let mut ignored_optional = manifest.pnpm_ignored_optional_dependencies();
    ignored_optional.extend(ws_config.ignored_optional_dependencies.iter().cloned());
    ignored_optional.extend(graph.ignored_optional_dependencies.iter().cloned());
    let workspace_packages = manifests
        .iter()
        .filter_map(|(_, member)| member.name.clone())
        .collect();
    let context = aube_resolver::LocalDependencyContext {
        project_root: cwd,
        manifests: &packages.manifests,
        overrides: &overrides,
        ignored_optional: &ignored_optional,
        workspace_packages: &workspace_packages,
        frozen,
        declared_peers_only: npm,
    };
    match aube_resolver::local_dependency_drift(graph, &context) {
        Some(reason) => DriftStatus::Stale { reason },
        None => DriftStatus::Fresh,
    }
}

/// A `--frozen-lockfile` install's verdict on its local packages: an error when
/// the lockfile is behind them, and otherwise whether a plain install would
/// still update it (the incumbent accepts the drift, or an archive the install
/// does not link changed, or one has no checksum yet), so the next install does
/// not warm-skip. The error is only about the archives the install links: `npm
/// ci --omit=dev` and pnpm's and bun's frozen production installs pass one
/// outside the selection.
async fn frozen_local_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    project: &LocalDriftProject<'_>,
    install_selection: &InstallSelection<'_>,
    hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> miette::Result<bool> {
    let has_archives = graph
        .packages
        .values()
        .any(|pkg| matches!(pkg.local_source, Some(LocalSource::Tarball(_))));
    let selected = has_archives.then(|| install_selection(graph)).transpose()?;
    let linked = selected.as_ref().unwrap_or(graph);
    let packages = LocalPackages::read(graph, kind, project, hook).await?;
    if let DriftStatus::Stale { reason } =
        local_package_drift(graph, kind, project, &packages, Some(linked))
    {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "lockfile is out of date with a local dependency: {reason}\n\
             help: run without --frozen-lockfile to update the lockfile"
        ));
    }
    Ok(matches!(
        local_package_drift(graph, kind, project, &packages, None),
        DriftStatus::Stale { .. }
    ))
}

/// What an install checks of the workspace projects that a lockfile of `kind` links. A
/// frozen one refuses what the project's own package manager refuses, and any other one
/// repairs whatever that tool would.
fn link_checks(
    ctx: &EngineContext,
    kind: LockfileKind,
    plain_ranges: PlainRanges,
    frozen: bool,
) -> LinkChecks {
    let name_alone = ProjectChecks {
        version: false,
        name: true,
    };
    match kind {
        // These have no such links: the reader finds the projects for each range.
        LockfileKind::Yarn | LockfileKind::YarnBerry => LinkChecks::default(),
        // As pnpm 12, which leaves these two alone because a Docker build can lack the
        // folder of a project, and by the catalog's range as well.
        LockfileKind::Aube => LinkChecks {
            gone: !frozen,
            unlisted: !frozen,
            unlinked: false,
            ..LinkChecks::ALL
        },
        LockfileKind::Bun => LinkChecks {
            catalog: name_alone,
            peer: name_alone,
            unlinked: false,
            ..LinkChecks::ALL
        },
        // npm links every workspace at the root, whatever range the root has for it, and
        // `npm ci` also a folder that is gone or not a workspace.
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => LinkChecks {
            root: name_alone,
            gone: !frozen,
            unlisted: !frozen,
            unlinked: false,
            ..LinkChecks::ALL
        },
        // Only a declared release says what CI's pnpm refuses. pnpm 11 has the checks in
        // its frozen install alone, but for the one of a project without a link.
        LockfileKind::Pnpm => {
            let since_12 = |minor| ctx.declared_pnpm.is_some() && ctx.pnpm_reaches((12, minor, 0));
            let frozen_11 =
                frozen && ctx.pnpm_reaches((11, 28, 0)) && !ctx.pnpm_reaches((12, 0, 0));
            LinkChecks {
                plain: ProjectChecks {
                    version: !frozen || frozen_11 || since_12(19),
                    name: since_12(19),
                },
                // pnpm before 12 links a project at any version for these.
                workspace: ProjectChecks {
                    version: frozen_11 || since_12(15),
                    name: since_12(15),
                },
                // No frozen install looks into the catalog, and pnpm 12 never does. (From
                // 11.28 pnpm refuses a link from a catalog even where it fits.)
                catalog: match frozen || ctx.member_pick == MemberPick::Pnpm12 {
                    true => ProjectChecks::default(),
                    false => ProjectChecks::ALL,
                },
                root: ProjectChecks::ALL,
                peer: match frozen_11 {
                    true => ProjectChecks::default(),
                    false => ProjectChecks::ALL,
                },
                gone: !frozen || frozen_11,
                unlisted: !frozen,
                unlinked: ctx.member_pick == MemberPick::Pnpm11
                    && plain_ranges != PlainRanges::Registry
                    && (!frozen || frozen_11),
            }
        }
    }
}

/// Whether `--frozen-lockfile` installs a lockfile whose local packages'
/// manifests have drifted, as Bun and npm do, and pnpm before 11.28.7.
fn frozen_accepts_local_drift(kind: LockfileKind) -> bool {
    match kind {
        LockfileKind::Bun | LockfileKind::Npm | LockfileKind::NpmShrinkwrap => true,
        LockfileKind::Pnpm => aube_util::engine_context().frozen_accepts_local_drift,
        _ => false,
    }
}

/// What a resolve starts from.
#[derive(Clone, Copy)]
pub(super) struct ResolveStart<'a> {
    pub graph: Option<&'a LockfileGraph>,
    pub reads: LockedReads,
}

impl<'a> ResolveStart<'a> {
    /// A resolve reuses a locked package without its manifest, and a `readPackage` hook, a
    /// package extension or `addMissingPeerTypes` applies to nothing else. After a change to
    /// one of them the versions stay, and every manifest is read again.
    pub(super) fn new(
        lockfile_pre_parse: Option<&'a (LockfileGraph, LockfileKind)>,
        mode: FrozenMode,
        revalidate_release_policy: bool,
        project_extensions: Option<&ProjectExtensions<'_>>,
        pnpmfile_checksum: &crate::pnpmfile::LockfileChecksum,
        settings: &aube_lockfile::LockfileSettings,
    ) -> Self {
        // Nor does a reused package have its publish time, for an age gate to be asked again.
        let lockfile = lockfile_pre_parse.filter(|_| !revalidate_release_policy);
        let is_stale = |(graph, kind): &(LockfileGraph, LockfileKind)| {
            let extensions = project_extensions.map(|it| it.drift(graph, *kind));
            let hooks = pnpmfile_drift(graph, *kind, pnpmfile_checksum);
            let types = settings.add_missing_peer_types != graph.settings.add_missing_peer_types;
            [extensions, Some(hooks)]
                .into_iter()
                .flatten()
                .any(|drift| drift != DriftStatus::Fresh)
                || kind.records_peer_contexts() && types
        };
        let reads = match mode {
            _ if lockfile.is_some_and(is_stale) => LockedReads::All,
            FrozenMode::No => LockedReads::WithoutIntegrity,
            _ => LockedReads::None,
        };
        Self {
            graph: lockfile.map(|(graph, _)| graph),
            reads,
        }
    }
}

/// The lockfile an install takes its packages from.
pub(super) struct SelectedLockfile {
    pub graph: LockfileGraph,
    pub kind: LockfileKind,
    /// Whether a plain install would update it: `--frozen-lockfile` goes ahead
    /// wherever the project's package manager does, a declaration that moved
    /// without moving a package included.
    pub behind: bool,
    /// What a plain install writes of it, though it resolves nothing.
    pub edited: Option<EditedLockfile>,
    /// Whether `graph` has rows that aren't in the file yet ([`LockfileGraph::edited`]).
    pub has_new_rows: bool,
}

/// What [`accept_frozen_lockfile`] compares the lockfile with.
struct FrozenProject<'a> {
    member_lockfiles: bool,
    workspace_catalogs: &'a crate::commands::CatalogMap,
    is_workspace_project: bool,
    plain_ranges: aube_util::pkg::PlainRanges,
    install_selection: &'a InstallSelection<'a>,
    allowed_sources: aube_util::AllowedSources,
    local: LocalDriftProject<'a>,
}

/// `manifests` as pnpm 12 compares them with a lockfile, and so a project of Nub's own: it
/// doesn't ask for the peers of a project the lockfile has nothing of.
fn less_unlisted_peers<'a>(
    graph: &LockfileGraph,
    kind: LockfileKind,
    manifests: &'a [(String, aube_manifest::PackageJson)],
) -> Cow<'a, [(String, aube_manifest::PackageJson)]> {
    let applies = kind == LockfileKind::Aube
        || kind == LockfileKind::Pnpm && aube_util::engine_context().pnpm_reaches((12, 0, 0));
    let is_unlisted = |importer: &str| importer != "." && !graph.importers.contains_key(importer);
    let mut with_peers = manifests
        .iter()
        .filter(|(importer, it)| !it.peer_dependencies.is_empty() && is_unlisted(importer));
    if !applies || with_peers.next().is_none() {
        return Cow::Borrowed(manifests);
    }
    let mut manifests = manifests.to_vec();
    for (importer, manifest) in &mut manifests {
        if is_unlisted(importer) {
            manifest.peer_dependencies.clear();
        }
    }
    Cow::Owned(manifests)
}

/// `manifests` without the projects that Bun left out of its lockfile.
fn less_left_out<'a>(
    graph: &LockfileGraph,
    manifests: &'a [(String, aube_manifest::PackageJson)],
) -> Cow<'a, [(String, aube_manifest::PackageJson)]> {
    if !manifests.iter().any(|it| graph.bun_leaves_out(it)) {
        return Cow::Borrowed(manifests);
    }
    let listed = manifests.iter().filter(|it| !graph.bun_leaves_out(it));
    Cow::Owned(listed.cloned().collect())
}

/// The graph `--frozen-lockfile` installs from the lockfile `graph` was read from,
/// or the error it stops with. It refuses what the project's own package manager
/// refuses, so CI that installs with that one installs with this one: pnpm when a
/// declaration's text changed, npm and Bun when the packages or the projects would
/// change. The lockfile itself is never written.
async fn accept_frozen_lockfile(
    mut graph: LockfileGraph,
    kind: LockfileKind,
    project: &FrozenProject<'_>,
    config: &LockfileConfig<'_>,
    hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> miette::Result<SelectedLockfile> {
    let LocalDriftProject {
        cwd,
        manifest,
        manifests,
        ws_config,
        ..
    } = project.local;
    let projects = project.local.projects();
    let catalogs = project.workspace_catalogs;
    let mut behind = project.is_workspace_project
        && matches!(kind, LockfileKind::Aube | LockfileKind::Pnpm)
        && graph.retain_projects(manifests);
    // A lockfile for npm lacks what `allow-git` and its siblings refused when it was
    // written, and this install would leave that out as well.
    let was_skipped = |importer: &str, spec: &str| match kind {
        LockfileKind::Pnpm => aube_util::engine_context().frozen_skips_unresolved_optionals(),
        LockfileKind::Npm | LockfileKind::NpmShrinkwrap => {
            let dir = cwd.join(importer);
            aube_resolver::refuse_new_source(&project.allowed_sources, spec, &dir).is_err()
        }
        _ => false,
    };
    behind |= graph.skip_unresolved_optionals(manifests, was_skipped);
    graph.restore_excluded_links(projects, project.plain_ranges);
    if let DriftStatus::Stale { reason } = graph.check_catalogs_drift(catalogs) {
        let home = match kind {
            LockfileKind::Bun => "package.json",
            _ => "pnpm-workspace.yaml",
        };
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "lockfile is out of date with {home}: {reason}\n\
             help: run without --frozen-lockfile to update the lockfile"
        ));
    }
    refuse_replaced_members(kind, &replaced_members(cwd, &graph, kind, manifests)?)?;
    let goes_without = |it: &&(String, _)| !declares_nothing(&it.1) && graph.bun_leaves_out(it);
    for (importer, _) in manifests.iter().filter(goes_without) {
        behind = true;
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PROJECT_NOT_IN_LOCKFILE,
            "{importer} is not in bun.lock, so nothing is installed for it"
        );
    }
    let manifests = &*less_left_out(&graph, manifests);
    let projects = aube_lockfile::Projects {
        manifests,
        ..projects
    };
    let outdated = |reason: String| {
        miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "lockfile is out of date with package.json: {reason}\n\
             help: run without --frozen-lockfile to update the lockfile, \
             or run `{} --no-frozen-lockfile` to regenerate it",
            aube_util::cmd("install")
        )
    };
    let lacks_an_empty_one = manifests.iter().any(|(importer, it)| {
        !graph.importers.contains_key(importer)
            && it.dependencies.is_empty()
            && it.dev_dependencies.is_empty()
            && it.optional_dependencies.is_empty()
    });
    let not_committed = |reason: String| {
        let whose = match lacks_an_empty_one {
            true => format!(
                ". An install by {} 0.11.9 or earlier left out a workspace package without \
                 dependencies, so this may not come from a change you made",
                aube_util::prog()
            ),
            false => String::new(),
        };
        miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "lockfile is out of date with package.json: {reason}\n\
             help: run `{}` and commit the lockfile{whose}",
            aube_util::cmd("install")
        )
    };
    let lists_projects = !project.member_lockfiles;
    if lists_projects
        && let DriftStatus::Stale { reason } = graph.check_frozen_projects(kind, projects)
    {
        return Err(not_committed(reason));
    }
    let root = manifests
        .iter()
        .find(|(importer, _)| importer == ".")
        .map_or(manifest, |(_, root)| root);
    if let DriftStatus::Stale { reason } = graph.check_resolution_metadata_drift(
        root,
        &ws_config.overrides,
        &ws_config.ignored_optional_dependencies,
        catalogs,
        kind,
    ) {
        return Err(outdated(reason));
    }
    let compared = match lists_projects {
        true => less_unlisted_peers(&graph, kind, manifests),
        false => Cow::Borrowed(manifests),
    };
    let compared = aube_lockfile::Projects {
        manifests: &compared,
        ..projects
    };
    let is_workspace = project.is_workspace_project;
    let drift = declarations_drift(
        &graph,
        kind,
        compared,
        manifest,
        ws_config,
        catalogs,
        is_workspace,
    );
    if let DriftStatus::Stale { reason } = drift {
        // The lockfile's directory is what its importers' paths start from.
        if project.member_lockfiles {
            return Err(outdated(reason));
        }
        graph = bind_to_manifests(
            &graph, kind, projects, manifest, ws_config, catalogs, reason,
        )?
        .map_err(outdated)?;
        behind = true;
    }
    // A classic yarn.lock's hole is filled instead, as Yarn 1 fills it
    // (`fill_missing_entries`).
    if kind != LockfileKind::Yarn
        && let DriftStatus::Stale { reason } = graph.check_required_entries(kind)
    {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "{} is broken: {reason}\n\
             help: run without --frozen-lockfile to repair it",
            kind.filename()
        ));
    }
    // Again after each change, since what takes a copy's place can be gone as well.
    while let Some(unasked) = unasked_npm_dependency(&graph, kind, projects, ws_config) {
        behind = true;
        match unasked.at_npm_ci {
            aube_resolver::AtNpmCi::Refuses(reason) => return Err(not_committed(reason)),
            aube_resolver::AtNpmCi::Installs(places) if places.is_empty() => break,
            aube_resolver::AtNpmCi::Installs(places) => graph.drop_npm_places(&places),
        }
    }
    let lockfile = cwd.join(kind.filename());
    behind |= !graph.unlinked_members.is_empty()
        || aube_lockfile::npm::misplaced_peer(&lockfile, &graph, manifest).is_some();
    behind |= frozen_local_drift(
        &graph,
        kind,
        &project.local,
        project.install_selection,
        hook,
    )
    .await?;
    // Bun installs a lockfile with an older list of the packages the project trusts.
    behind |= super::bun_project_trusts(kind, &graph, manifests)
        && !aube_lockfile::records_trusted_dependencies(&graph, cwd, manifest);
    // `bun install --frozen-lockfile` compares no patch and applies the ones the
    // project declares now. A `bun.lock` records each one's path and no hash.
    if kind == LockfileKind::Bun {
        let (declared, hashes) = crate::patches::effective_patch_config(cwd)?;
        behind |=
            graph.check_patched_dependencies_drift(kind, &declared, &hashes) != DriftStatus::Fresh;
        graph.patched_dependencies = declared;
    }
    // The recorded config (patches, packageExtensions, the pnpmfile): pnpm
    // rejects a change to it as ERR_PNPM_LOCKFILE_CONFIG_MISMATCH.
    if let Some(ConfigDrift { what, reason, .. }) =
        lockfile_config_drift(cwd, &graph, kind, config)?
    {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "lockfile is out of date with the project's {what}: {reason}\n\
             help: run without --frozen-lockfile to update the lockfile"
        ));
    }
    // It may lack what earlier versions didn't write.
    let plain = LockfileConfig {
        frozen: false,
        ..*config
    };
    behind |= lockfile_config_drift(cwd, &graph, kind, &plain)?.is_some();
    Ok(SelectedLockfile {
        graph,
        kind,
        behind,
        edited: None,
        has_new_rows: false,
    })
}

/// What an install that may write the lockfile makes of the one the project has.
enum Verdict {
    /// It resolves again, for this reason.
    Stale(String),
    /// The packages in it stand. What it says of the projects may have to be written.
    Current(Option<EditedLockfile>),
}

/// What a lockfile is compared with before an install does without a resolve.
struct Compared<'a> {
    project: &'a LocalDriftProject<'a>,
    config: &'a LockfileConfig<'a>,
    catalogs: &'a crate::commands::CatalogMap,
    is_workspace_project: bool,
    missing_optionals: &'a MissingOptionals<'a>,
}

/// The lockfile, borrowed as it is or with an edit of the rows for what the projects changed,
/// and what else a plain install writes of it. `None` if it has to resolve.
async fn usable_lockfile<'g>(
    graph: &'g LockfileGraph,
    kind: LockfileKind,
    compared: &Compared<'_>,
    mode: FrozenMode,
    reuse: Reuse,
    mut hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> miette::Result<Option<(Cow<'g, LockfileGraph>, Option<EditedLockfile>)>> {
    let resolves = matches!(mode, FrozenMode::No | FrozenMode::Fix);
    let keeps_current = !resolves || reuse.keeps_current;
    if keeps_current {
        match lockfile_verdict(graph, kind, compared, hook.as_deref_mut()).await? {
            Verdict::Current(edited) => return Ok(Some((Cow::Borrowed(graph), edited))),
            Verdict::Stale(reason) => tracing::debug!("Lockfile out of date ({reason})"),
        }
    }
    let Compared {
        project, catalogs, ..
    } = *compared;
    let changes = reuse.edits.map(|edits| aube_lockfile::Changes {
        projects: project.projects(),
        is_workspace: compared.is_workspace_project,
        overrides: &project.ws_config.overrides,
        ignored_optional: &project.ws_config.ignored_optional_dependencies,
        catalogs,
        picks_lowest: reuse.picks_lowest,
        edits,
    });
    let Some(edited) = changes.and_then(|changes| graph.edited(changes)) else {
        return Ok(None);
    };
    // pnpm resolves for an `add` that leaves the projects as they were.
    if !keeps_current && matches!(edited, Cow::Borrowed(_)) {
        return Ok(None);
    }
    let mut edited = edited.into_owned();
    // A patch that matches nothing is for the resolve to refuse.
    if crate::patches::record_patches_on_graph(project.cwd, &mut edited, kind).is_err() {
        return Ok(None);
    }
    let verdict = lockfile_verdict(&edited, kind, compared, hook).await?;
    Ok(match verdict {
        Verdict::Current(fields) => Some((Cow::Owned(edited), fields)),
        Verdict::Stale(reason) => {
            tracing::debug!("An edit doesn't bring the lockfile up to date ({reason})");
            None
        }
    })
}

fn stale(status: DriftStatus) -> Option<String> {
    match status {
        DriftStatus::Stale { reason } => Some(reason),
        DriftStatus::Fresh => None,
    }
}

/// How a lockfile, read into `graph`, differs from what the projects and the workspace declare.
fn declared_drift(
    graph: &LockfileGraph,
    kind: LockfileKind,
    projects: aube_lockfile::Projects<'_>,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    catalogs: &crate::commands::CatalogMap,
    is_workspace_project: bool,
) -> Option<String> {
    let projects_drift = || {
        stale(graph.check_drift_workspace_for_kind(
            projects,
            &ws_config.overrides,
            &ws_config.ignored_optional_dependencies,
            catalogs,
            is_workspace_project,
            kind,
        ))
    };
    stale(graph.check_catalogs_drift(catalogs))
        .or_else(projects_drift)
        .or_else(|| stale(graph.check_required_entries(kind)))
}

/// Whether the projects at `cwd` declare something that their lockfile lacks or has otherwise.
/// One that is only in the lockfile doesn't count, as in a frozen install.
pub(crate) fn lockfile_lacks_an_edit(
    cwd: &Path,
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    catalogs: &crate::commands::CatalogMap,
) -> miette::Result<bool> {
    let members = aube_workspace::find_workspace_packages(cwd).map_err(miette::Report::new)?;
    let mut manifests = vec![(".".to_string(), manifest.clone())];
    manifests.extend(crate::commands::member_manifests(cwd, &members)?);
    let projects = aube_lockfile::Projects {
        root: cwd,
        manifests: &manifests,
        read: &|path| aube_manifest::PackageJson::from_path(path).ok(),
    };
    let lacks = |(graph, kind)| {
        declared_drift(&graph, kind, projects, ws_config, catalogs, false).is_some()
            || unasked_npm_dependency(&graph, kind, projects, ws_config).is_some()
    };
    Ok(super::workspace::read_lockfiles(cwd, &manifests).is_none_or(lacks))
}

/// Compare a lockfile, read into `graph`, with everything that such an install goes by.
async fn lockfile_verdict(
    graph: &LockfileGraph,
    kind: LockfileKind,
    compared: &Compared<'_>,
    hook: Option<&mut Box<dyn ReadPackageHook>>,
) -> miette::Result<Verdict> {
    let Compared {
        project,
        config,
        catalogs,
        is_workspace_project,
        missing_optionals,
    } = *compared;
    let LocalDriftProject {
        cwd,
        manifest,
        ws_config,
        ..
    } = *project;
    let projects = project.projects();
    let declared = declared_drift(
        graph,
        kind,
        projects,
        ws_config,
        catalogs,
        is_workspace_project,
    );
    if let Some(reason) = declared {
        return Ok(Verdict::Stale(reason));
    }
    let recorded = lockfile_config_drift(cwd, graph, kind, config)?;
    let edited = match recorded {
        None => None,
        Some(drift) => {
            let here = drift.only_fields && !config.member_lockfiles;
            let edited = here.then(|| {
                let projects = project.projects();
                graph.with_projects_now(cwd, kind, manifest, projects, config.plain_ranges)
            });
            match edited.flatten() {
                Some(edited) => Some(edited),
                None => return Ok(Verdict::Stale(drift.reason)),
            }
        }
    };
    let packages = LocalPackages::read(graph, kind, project, hook).await?;
    let unasked = || {
        let unasked = unasked_npm_dependency(graph, kind, project.projects(), project.ws_config);
        unasked.map(|unasked| unasked.reason)
    };
    let local = stale(local_package_drift(graph, kind, project, &packages, None)).or_else(unasked);
    let reason = match local {
        None => stale(misplaced_package_drift(
            cwd,
            &cwd.join(kind.filename()),
            manifest,
            graph,
            kind,
            project.manifests,
        )?),
        local => local,
    };
    let reason = match reason {
        None => missing_optionals.first_to_add(graph, kind).await,
        reason => reason,
    };
    Ok(match reason {
        Some(reason) => Verdict::Stale(reason),
        None => Verdict::Current(edited),
    })
}

pub(super) fn declares_nothing(manifest: &aube_manifest::PackageJson) -> bool {
    manifest.dependencies.is_empty()
        && manifest.dev_dependencies.is_empty()
        && manifest.optional_dependencies.is_empty()
        && manifest.peer_dependencies.is_empty()
}

pub(super) async fn select_lockfile_result(
    input: SelectLockfileInput<'_>,
) -> miette::Result<Result<SelectedLockfile, aube_lockfile::Error>> {
    let SelectLockfileInput {
        lockfile_enabled,
        mode,
        reuse,
        cwd,
        manifest,
        parse_options,
        manifests,
        read_package,
        ws_config,
        workspace_catalogs,
        is_workspace_project,
        write_kind,
        lockfile_pre_parse,
        lockfile_conflicted,
        revalidate_release_policy,
        project_extensions,
        pnpmfile_checksum,
        dependency_policy,
        member_lockfiles,
        install_selection,
        allowed_sources,
        strict_no_lockfile,
        read_manifest,
        recorded_settings,
        missing_optionals,
    } = input;
    let local_project = LocalDriftProject {
        cwd,
        manifest,
        manifests,
        ws_config,
        dependency_policy,
        read_manifest,
        plain_ranges: parse_options.plain_ranges,
    };
    let config = LockfileConfig {
        package_extensions: project_extensions,
        recorded_extensions: dependency_policy.recorded_extensions.as_ref(),
        pnpmfile_checksum,
        settings: recorded_settings,
        projects: local_project.projects(),
        member_lockfiles,
        plain_ranges: parse_options.plain_ranges,
        frozen: mode == FrozenMode::Frozen,
    };
    if !lockfile_enabled {
        tracing::debug!("no lockfile: skipping lockfile parse, re-resolving");
        return Ok(Err(aube_lockfile::Error::NotFound(cwd.to_path_buf())));
    }
    match mode {
        FrozenMode::Frozen => {
            // Use the lockfile, but error out on any drift across all workspace importers.
            let mut parsed =
                aube_lockfile::parse_lockfile_with_kind_and_options(cwd, manifest, parse_options);
            if member_lockfiles && matches!(parsed, Ok(_) | Err(aube_lockfile::Error::NotFound(_)))
            {
                let read = super::workspace::lenient_reader(cwd, parse_options);
                let (folded, mismatch) = super::workspace::fold_member_lockfiles(
                    parsed.ok(),
                    write_kind,
                    manifests,
                    read,
                )?;
                if let Some(reason) = mismatch {
                    return Err(miette!(
                        code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
                        "lockfile is out of date: {reason}\n\
                         help: run without --frozen-lockfile to update the lockfile"
                    ));
                }
                parsed = folded.ok_or_else(|| aube_lockfile::Error::NotFound(cwd.to_path_buf()));
            }
            match parsed {
                Ok((graph, kind)) => {
                    let project = FrozenProject {
                        member_lockfiles,
                        workspace_catalogs,
                        is_workspace_project,
                        plain_ranges: parse_options.plain_ranges,
                        install_selection,
                        allowed_sources,
                        local: local_project,
                    };
                    accept_frozen_lockfile(graph, kind, &project, &config, read_package)
                        .await
                        .map(Ok)
                }
                // pnpm and Bun install projects that declare nothing without one.
                Err(aube_lockfile::Error::NotFound(_))
                    if strict_no_lockfile && manifests.iter().all(|(_, m)| declares_nothing(m)) =>
                {
                    let importers = manifests.iter().map(|(path, _)| (path.clone(), Vec::new()));
                    Ok(Ok(SelectedLockfile {
                        graph: LockfileGraph {
                            importers: importers.collect(),
                            ..Default::default()
                        },
                        kind: write_kind,
                        behind: false,
                        edited: None,
                        has_new_rows: false,
                    }))
                }
                Err(e) => Ok(Err(e)),
            }
        }
        // `NotFound` has the caller resolve, with the lockfile as the resolver's hint.
        FrozenMode::Prefer | FrozenMode::No | FrozenMode::Fix => {
            let usable = match lockfile_pre_parse {
                _ if revalidate_release_policy => {
                    tracing::debug!(
                        "active release-age policy requires lockfile-pick revalidation"
                    );
                    None
                }
                Some(_) if lockfile_conflicted => {
                    tracing::debug!("Lockfile had Git conflict markers");
                    None
                }
                Some((graph, kind)) => {
                    let compared = Compared {
                        project: &local_project,
                        config: &config,
                        catalogs: workspace_catalogs,
                        is_workspace_project,
                        missing_optionals,
                    };
                    let usable =
                        usable_lockfile(graph, *kind, &compared, mode, reuse, read_package).await?;
                    usable.map(|(graph, edited)| SelectedLockfile {
                        has_new_rows: matches!(graph, Cow::Owned(_)),
                        graph: graph.into_owned(),
                        kind: *kind,
                        behind: false,
                        edited,
                    })
                }
                None => None,
            };
            Ok(usable.ok_or_else(|| aube_lockfile::Error::NotFound(cwd.to_path_buf())))
        }
    }
}

/// The overrides of the project and those its lockfile was made with.
fn overrides_that_apply(
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    graph: &LockfileGraph,
) -> aube_util::overrides::OverrideMap {
    let mut overrides = manifest.overrides_map();
    overrides.extend(ws_config.overrides.clone());
    overrides.extend(graph.overrides.clone());
    overrides
}

/// Whether the trimmed `graph` has to be resolved for what the lockfile lacked before. The
/// frozen install that follows a `remove` would refuse it, or a plain one repair it.
pub(crate) fn lacks_what_projects_ask(
    cwd: &Path,
    manifest: &aube_manifest::PackageJson,
    ws_config: &aube_manifest::workspace::WorkspaceConfig,
    graph: &LockfileGraph,
    kind: LockfileKind,
) -> miette::Result<bool> {
    let members = aube_workspace::find_workspace_packages(cwd).map_err(miette::Report::new)?;
    let mut manifests = vec![(".".to_string(), manifest.clone())];
    manifests.extend(crate::commands::member_manifests(cwd, &members)?);
    let projects = aube_lockfile::Projects {
        root: cwd,
        manifests: &manifests,
        read: &|path| aube_manifest::PackageJson::from_path(path).ok(),
    };
    let plain_ranges = crate::commands::with_settings_ctx(cwd, crate::commands::plain_ranges);
    let checks = link_checks(&aube_util::engine_context(), kind, plain_ranges, true);
    let overrides = overrides_that_apply(manifest, ws_config, graph);
    Ok(
        graph.check_frozen_projects(kind, projects) != DriftStatus::Fresh
            || graph.check_project_links(projects, &overrides, checks) != DriftStatus::Fresh
            || unasked_npm_dependency(graph, kind, projects, ws_config).is_some(),
    )
}

/// Asks the registry for the optional packages that npm's lockfile lacks
/// ([`aube_resolver::missing_optionals`]), such as the binary of a tool for another platform.
///
/// Only the registry tells one that is missing from one that can't be had. So this resolves
/// as an install does that may write the lockfile, but only if the lockfile lacks something.
/// The install works without such a package, so it asks once, doesn't wait for long, and
/// takes the lockfile as it is if there is no answer.
pub(super) struct MissingOptionals<'a> {
    pub manifests: &'a [(String, aube_manifest::PackageJson)],
    pub members: &'a aube_workspace::Members,
    pub network_mode: aube_registry::NetworkMode,
    /// A resolver that doesn't ask twice.
    pub resolver_for: &'a (dyn Fn(LockfileKind) -> miette::Result<aube_resolver::Resolver> + Sync),
    /// Whether the lockfile lacks something that the registry gave no answer for, so that the
    /// next install has to ask again.
    pub is_unanswered: std::sync::atomic::AtomicBool,
}

impl MissingOptionals<'_> {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    /// What the lockfile lacks, with the package that the registry has.
    async fn to_add(
        &self,
        graph: &LockfileGraph,
        kind: LockfileKind,
    ) -> Vec<(aube_resolver::MissingOptional, aube_lockfile::LockedPackage)> {
        let missing = aube_resolver::missing_optionals(graph);
        if missing.is_empty() {
            return Vec::new();
        }
        let ask_again = || (self.is_unanswered).store(true, std::sync::atomic::Ordering::Relaxed);
        if self.network_mode == aube_registry::NetworkMode::Offline {
            ask_again();
            return Vec::new();
        }
        let resolve = async {
            let mut resolver = (self.resolver_for)(kind)?
                .with_unfetched_optionals(aube_resolver::UnfetchedOptionals::Ignored);
            let resolved = resolver.resolve_workspace(self.manifests, Some(graph), self.members);
            resolved.await.map_err(miette::Report::new)
        };
        let resolved = tokio::time::timeout(Self::TIMEOUT, resolve).await;
        let resolved = match resolved.unwrap_or_else(|_| Err(miette!("no answer in time"))) {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::debug!("not known what the lockfile lacks: {error}");
                ask_again();
                return Vec::new();
            }
        };
        if resolved.is_unfinished {
            ask_again();
        }
        let added = |it: &aube_resolver::MissingOptional| {
            let is_same = |key: &str| aube_lockfile::without_peers(key) == it.package;
            let mut same = resolved.packages.iter().filter(|(key, _)| is_same(key));
            same.find_map(|(_, package)| {
                let target = resolved.edge_target(&it.name, package.dependencies.get(&it.name)?)?;
                resolved.packages.get(&target).cloned()
            })
        };
        let found = missing.into_iter().filter_map(|it| {
            let added = added(&it)?;
            Some((it, added))
        });
        found.collect()
    }

    /// Why a plain install resolves again, if the registry has something that is missing.
    async fn first_to_add(&self, graph: &LockfileGraph, kind: LockfileKind) -> Option<String> {
        let (missing, added) = self.to_add(graph, kind).await.into_iter().next()?;
        let (added, package) = (added.spec_key(), missing.package);
        Some(format!("no entry for {added}, which {package} depends on"))
    }

    /// Refuse the lockfile of a frozen install that lacks a package which `npm ci` looks for.
    /// Warn where the project's npm doesn't look. Returns whether it lacks any, so that a
    /// plain install looks for them again.
    pub(super) async fn check_frozen(&self, lockfile: &SelectedLockfile) -> miette::Result<bool> {
        let SelectedLockfile { graph, kind, .. } = lockfile;
        let mut found = self.to_add(graph, *kind).await;
        let looks_for = |it: &aube_resolver::MissingOptional| {
            it.is_below_root && aube_util::engine_context().npm_ci_adds_optionals
        };
        // One for this platform first, since that is what the tool goes without here.
        let here = aube_resolver::platform::SupportedArchitectures::default();
        found.sort_by_key(|(it, added)| {
            let (os, cpu, libc) = (&added.os, &added.cpu, &added.libc);
            let runs_here = aube_resolver::platform::is_supported(os, cpu, libc, &here);
            (!looks_for(it), !runs_here)
        });
        let Some((first, added)) = found.first() else {
            return Ok(!aube_resolver::missing_optionals(graph).is_empty());
        };
        let (lockfile, added, package) = (kind.filename(), added.spec_key(), &first.package);
        let lacks = match found.len() {
            1 => {
                format!("{lockfile} has no entry for {added}, an optional dependency of {package}")
            }
            count => format!(
                "{lockfile} has no entries for {count} optional packages, such as {added}, a \
                 dependency of {package}"
            ),
        };
        let install = aube_util::cmd("install");
        if looks_for(first) {
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
                "{lacks}\nhelp: run `{install}` and commit the lockfile"
            ));
        }
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE,
            "{lacks}. Run `{install}` and commit the lockfile"
        );
        Ok(true)
    }
}

/// Set the manifest fields that a yarn v1 lockfile and npm's of version 1 don't record:
/// `os`/`cpu`/`libc`, `engines`, and the peer dependencies.
///
/// Yarn v1 reads all of these from each package's own manifest at install
/// time, and npm fetches them. Without the platform fields `filter_graph` installs
/// every variant of a native package (`@rolldown/binding-*`, `@esbuild/*`), and
/// `fsevents` on Linux; without the peers the isolated layout links none of them,
/// and `react-dom` can't find `react`.
///
/// npm's doesn't say either which dependencies of an optional package are optional.
fn set_package_metadata(
    pkg: &mut aube_lockfile::LockedPackage,
    manifest: &aube_resolver::LocalManifest,
) {
    pkg.os = manifest.os.clone();
    pkg.cpu = manifest.cpu.clone();
    // npm's abbreviated packument has none, so without one it's still unknown.
    if !manifest.libc.is_unset() {
        pkg.libc = manifest.libc.clone();
    }
    pkg.engines = manifest.engines.clone();
    let optional = |name: &String| manifest.optional_dependencies.contains_key(name);
    let edges = pkg.dependencies.iter().filter(|(name, _)| optional(name));
    pkg.optional_dependencies
        .extend(edges.map(|(name, edge)| (name.clone(), edge.clone())));
    pkg.peer_dependencies = manifest.peer_dependencies.clone();
    pkg.peer_dependencies_meta = peer_dependencies_meta(manifest);
}

fn peer_dependencies_meta(
    manifest: &aube_resolver::LocalManifest,
) -> BTreeMap<String, aube_lockfile::PeerDepMeta> {
    let peers = manifest.peer_dependencies_meta.iter();
    peers
        .map(|(name, peer)| {
            let optional = peer.optional;
            (name.clone(), aube_lockfile::PeerDepMeta { optional })
        })
        .collect()
}

/// [`set_package_metadata`] from every manifest on disk. Returns the keys of the
/// registry packages without one.
pub(super) fn fill_package_metadata_from_disk(
    graph: &mut LockfileGraph,
    store: &aube_store::Store,
    project_dir: &Path,
) -> std::collections::BTreeSet<String> {
    fill_from_manifests_on_disk(graph, store, project_dir, set_package_metadata)
}

/// Set the ranges a pnpm lockfile doesn't record.
fn set_declared_ranges(
    pkg: &mut aube_lockfile::LockedPackage,
    manifest: &aube_resolver::LocalManifest,
) {
    pkg.declared_dependencies = manifest.dependencies.clone();
    pkg.declared_dependencies
        .extend(manifest.optional_dependencies.clone());
    pkg.declared_optional = manifest.optional_dependencies.keys().cloned().collect();
    pkg.declared_dependencies_known = true;
}

/// Run `set` on every package whose manifest is on disk: in the store, or at a
/// local path. Returns the keys of the registry packages it has no manifest for.
fn fill_from_manifests_on_disk(
    graph: &mut LockfileGraph,
    store: &aube_store::Store,
    project_dir: &Path,
    set: impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest) + Sync,
) -> std::collections::BTreeSet<String> {
    use rayon::prelude::*;

    let read_keys = StoreReadKeys::new(project_dir, graph);
    graph
        .packages
        .par_iter_mut()
        .filter_map(|(key, pkg)| {
            let manifest = match &pkg.local_source {
                Some(local @ (LocalSource::Directory(_) | LocalSource::Tarball(_))) => {
                    aube_resolver::read_local_manifest(local, project_dir).ok()
                }
                Some(_) => return None,
                None => stored_manifest(store, pkg, &read_keys),
            };
            let Some(manifest) = manifest else {
                return pkg.local_source.is_none().then(|| key.clone());
            };
            set(pkg, &manifest);
            None
        })
        .collect()
}

/// [`fill_from_manifests_on_disk`] for the packages that aren't there: from the
/// (cached) abbreviated packument when it describes the locked tarball (see
/// [`describes_locked_artifact`]), so metadata for some other build never stands
/// in for it. A package without one is left as it is.
async fn fill_from_registry_manifests(
    graph: &mut LockfileGraph,
    keys: impl IntoIterator<Item = String>,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    wants_all: impl Fn(&aube_registry::VersionMetadata) -> bool,
    set: impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest),
) {
    let set = |pkg: &mut aube_lockfile::LockedPackage, meta: &aube_registry::VersionMetadata| {
        if describes_locked_artifact(meta, pkg) {
            set(pkg, meta);
        }
    };
    for_each_locked_version(graph, keys, client, packument_cache_dir, wants_all, set).await;
}

/// Whether to ask for the `libc` of a version, which npm's abbreviated packument leaves out.
/// Packages for other systems have none.
fn lacks_libc(meta: &aube_registry::VersionMetadata) -> bool {
    meta.libc.is_unset() && meta.os.as_slice().iter().any(|os| os == "linux")
}

/// Everything that a resolve takes from a package's manifest, for a lockfile that is about to
/// say it.
fn set_resolved_metadata(
    pkg: &mut aube_lockfile::LockedPackage,
    manifest: &aube_resolver::LocalManifest,
) {
    set_package_metadata(pkg, manifest);
    set_manifest_fields(pkg, manifest);
}

/// [`set_resolved_metadata`] for a package that has its platforms, and the peers that a
/// resolve gives it. npm's lockfile has those of the manifest instead.
fn set_manifest_fields(
    pkg: &mut aube_lockfile::LockedPackage,
    manifest: &aube_resolver::LocalManifest,
) {
    let bin_name = pkg.registry_name().to_string();
    aube_resolver::set_manifest_fields(pkg, manifest, &bin_name);
    let peers = aube_lockfile::ManifestPeers {
        peer_dependencies: manifest.peer_dependencies.clone(),
        peer_dependencies_meta: peer_dependencies_meta(manifest),
    };
    pkg.manifest_peers = peers.unless_same(&pkg.peer_dependencies, &pkg.peer_dependencies_meta);
}

/// `set` with each manifest as the project's `packageExtensions` leave it, if `rules` has some
/// for a lockfile that records what they did. A package that lacks what they add was locked
/// without them.
fn with_extensions(
    rules: Option<&aube_resolver::RecordedExtensions>,
    set: impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest) + Sync,
) -> impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest) + Sync {
    move |pkg, manifest| {
        let applied = rules.and_then(|rules| {
            let mut extended = manifest.clone();
            let source = pkg.local_source.as_ref();
            let applied = rules.extend(&mut extended, source).ok()??;
            let mut added = applied.dependencies.iter();
            let is_locked = added.all(|name| pkg.dependencies.contains_key(name));
            is_locked.then_some((extended, applied))
        });
        match applied {
            Some((extended, applied)) => {
                set(pkg, &extended);
                pkg.applied_extension = Some(applied);
            }
            None => set(pkg, manifest),
        }
    }
}

/// Where packages from git and archives are from, with the manifest of each, by its key.
type Sources = BTreeMap<String, (LocalSource, aube_resolver::LocalManifest)>;

/// Whether `package` is from a commit or the address of an archive.
fn is_from_elsewhere(package: &aube_lockfile::LockedPackage) -> bool {
    matches!(
        package.local_source,
        Some(LocalSource::Git(_) | LocalSource::RemoteTarball(_))
    )
}

/// Read the packages of `graph` from git and archives that are `wanted`, as a resolve does
/// ([`aube_resolver::read_locked_source`]), and give each its version and its own name, which
/// not every lockfile has. An install takes the checkouts from the cache then. One that can't
/// be had now isn't in the result.
async fn read_sources(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    project_dir: &Path,
    with_hash: bool,
    wanted: impl Fn(&aube_lockfile::LockedPackage) -> bool,
) -> Sources {
    use futures_util::StreamExt;

    let packages = graph.packages.iter();
    let packages = packages.filter(|(_, pkg)| is_from_elsewhere(pkg) && wanted(pkg));
    let packages: Vec<(String, aube_lockfile::LockedPackage)> = packages
        .map(|(key, pkg)| (key.clone(), pkg.clone()))
        .collect();
    if packages.is_empty() {
        return Sources::new();
    }
    let hosts = &crate::commands::with_settings_ctx(project_dir, |ctx| {
        super::settings::resolve_git_shallow_hosts(ctx)
    });
    let mut read = futures_util::stream::iter(packages)
        .map(|(key, pkg)| async move {
            let read = aube_resolver::read_locked_source(&pkg, with_hash, hosts, client).await;
            (key, read)
        })
        .buffer_unordered(16);
    let mut sources = Sources::new();
    while let Some((key, read)) = read.next().await {
        match read {
            Ok(read) => sources.extend(read.map(|read| (key, read))),
            Err(e) => tracing::debug!("{key} stays as the lockfile has it: {e}"),
        }
    }
    drop(read);
    for (key, (_, manifest)) in &sources {
        let pkg = graph.packages.get_mut(key).expect("read from there");
        if pkg.version_unrecorded {
            pkg.version.clone_from(&manifest.version);
            pkg.version_unrecorded = false;
        }
        if pkg.alias_of.is_none() && !manifest.name.is_empty() && manifest.name != pkg.name {
            pkg.alias_of = Some(manifest.name.clone());
        }
    }
    sources
}

/// Run `set` on every package of `graph`. The registry is asked about all of its packages, so
/// what is written doesn't depend on the store. That is for what the registry can't tell,
/// such as offline. `sources` has the packages from git and archives. Returns the keys of the
/// packages whose manifest none of them has.
///
/// `target` is what the graph is for. npm's lockfile has all that a manifest says of a
/// package, and the others have the `libc`.
async fn fill_from_every_manifest(
    graph: &mut LockfileGraph,
    target: LockfileKind,
    sources: &Sources,
    client: &aube_registry::client::RegistryClient,
    project_dir: &Path,
    set: impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest) + Sync,
) -> miette::Result<std::collections::BTreeSet<String>> {
    let store = crate::commands::open_store_for_maintenance(project_dir)?;
    let mut unread = fill_from_manifests_on_disk(graph, &store, project_dir, &set);
    for (key, pkg) in &mut graph.packages {
        match sources.get(key) {
            Some((_, manifest)) => set(pkg, manifest),
            None if is_from_elsewhere(pkg) => {
                unread.insert(key.clone());
            }
            None => {}
        }
    }
    let of_registry = |pkg: &aube_lockfile::LockedPackage| pkg.local_source.is_none();
    let Some(first) = graph.packages.values().find(|pkg| of_registry(pkg)) else {
        return Ok(unread);
    };
    let cache = crate::commands::packument_cache_dir_for_cwd(project_dir);
    if registry_answers(first, client, &cache, project_dir).await? {
        let packages = graph.packages.iter().filter(|(_, pkg)| of_registry(pkg));
        let keys: Vec<String> = packages.map(|(key, _)| key.clone()).collect();
        let wants_all = |meta: &aube_registry::VersionMetadata| {
            lacks_libc(meta) || target.is_npm() && meta.license.is_unset()
        };
        for_each_locked_version(graph, keys, client, &cache, wants_all, |pkg, meta| {
            if describes_locked_artifact(meta, pkg) {
                set(pkg, meta);
                unread.remove(&pkg.dep_path);
            }
        })
        .await;
    }
    Ok(unread)
}

/// Whether there is a registry to ask about `package`, or its answer from before. Without a
/// network every fetch would go through its retries, minutes in all.
async fn registry_answers(
    package: &aube_lockfile::LockedPackage,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    project_dir: &Path,
) -> miette::Result<bool> {
    use aube_registry::Error::{Http, NetworkDenied};

    let probe = crate::commands::make_client(project_dir)
        .with_network_mode(client.network_mode())
        .with_quick_retries(1);
    let package = crate::commands::locked_package(client, package)?;
    let answer = probe
        .fetch_packument_cached(&package, packument_cache_dir)
        .await;
    Ok(!matches!(answer, Err(Http(_) | NetworkDenied(_))))
}

/// `locked` with what npm's later lockfiles say of each package, if it was read from one of
/// version 1. A resolve takes a locked package as it is, and what it writes is version 3,
/// which claims to say where a package runs and which peers it needs.
pub(crate) async fn with_later_npm_fields(
    locked: Option<&LockfileGraph>,
    client: &aube_registry::client::RegistryClient,
    project_dir: &Path,
) -> miette::Result<Option<LockfileGraph>> {
    let Some(locked) = locked.filter(|it| it.npm_header.lockfile_version == Some(1)) else {
        return Ok(None);
    };
    let mut graph = locked.clone();
    let sources = read_sources(&mut graph, client, project_dir, false, |_| true).await;
    let set = |pkg: &mut aube_lockfile::LockedPackage, manifest: &_| {
        set_resolved_metadata(pkg, manifest);
        set_declared_ranges(pkg, manifest);
    };
    let target = LockfileKind::Npm;
    let unread =
        fill_from_every_manifest(&mut graph, target, &sources, client, project_dir, set).await?;
    warn_of_unread_manifests(&unread);
    graph.bind_npm_peers();
    graph.npm_header.lockfile_version = Some(3);
    Ok(Some(graph))
}

fn warn_of_unread_manifests(unread: &std::collections::BTreeSet<String>) {
    if !unread.is_empty() {
        let unread: Vec<&str> = unread.iter().map(String::as_str).collect();
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
            "could not read the manifests of {} packages, so the new lockfile only has what the \
             old one says of them: {}",
            unread.len(),
            first_few(&unread),
        );
    }
}

/// Run `f` on each package of `keys` with the (cached) packument's entry for
/// the version it is locked to, if there is one. The packument is npm's abbreviated one, and
/// the entries that `wants_all` picks also have what that leaves out.
async fn for_each_locked_version(
    graph: &mut LockfileGraph,
    keys: impl IntoIterator<Item = String>,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    wants_all: impl Fn(&aube_registry::VersionMetadata) -> bool,
    mut f: impl FnMut(&mut aube_lockfile::LockedPackage, &aube_registry::VersionMetadata),
) {
    use futures_util::StreamExt;

    let mut by_package: std::collections::BTreeMap<RegistryPackage, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    for key in keys {
        if let Some(pkg) = graph.packages.get(&key)
            && let Ok(package) = crate::commands::locked_package(client, pkg)
        {
            let locked = (key, pkg.version.clone());
            by_package.entry(package).or_default().push(locked);
        }
    }
    let wants_all = &wants_all;
    let mut fetched = futures_util::stream::iter(by_package)
        .map(|(package, locked)| async move {
            let is_locked = |meta: &aube_registry::VersionMetadata| {
                locked.iter().any(|(_, version)| *version == meta.version)
            };
            let result = client
                .fetch_packument_completed(&package, packument_cache_dir, |meta| {
                    is_locked(meta) && wants_all(meta)
                })
                .await;
            (package, locked, result)
        })
        .buffer_unordered(64);
    while let Some((package, locked, result)) = fetched.next().await {
        let packument = match result {
            Ok(packument) => packument,
            Err(e) => {
                tracing::debug!("no registry metadata for {}: {e}", package.name());
                continue;
            }
        };
        for (key, version) in locked {
            if let Some(pkg) = graph.packages.get_mut(&key)
                && let Some(meta) = packument.versions.get(&version)
            {
                f(pkg, meta);
            }
        }
    }
}

/// The metadata an install needs before it knows what to download. Every
/// package it can read from disk is filled in; an optional one it can't is
/// filled in from the registry, so a binding for another platform than those
/// `supported` is never downloaded to find that out. Returns the keys still
/// without a manifest, for the install to download and read.
pub(super) async fn fill_package_metadata_before_fetch(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    store: &aube_store::Store,
    project_dir: &Path,
    supported: &aube_resolver::SupportedArchitectures,
) -> std::collections::BTreeSet<String> {
    // One that doesn't run here anyway needs no further question.
    let wants_all = |meta: &aube_registry::VersionMetadata| {
        lacks_libc(meta) && aube_resolver::is_supported(&meta.os, &meta.cpu, &[], supported)
    };
    let missing = fill_package_metadata_from_disk(graph, store, project_dir);
    let mut asked = std::collections::BTreeSet::new();
    // What a package says about its own dependencies can make more of them optional.
    loop {
        let mut optional = optional_targets(graph);
        optional.retain(|key| missing.contains(key) && asked.insert(key.clone()));
        if optional.is_empty() {
            return missing;
        }
        fill_from_registry_manifests(
            graph,
            optional,
            client,
            packument_cache_dir,
            wants_all,
            set_package_metadata,
        )
        .await;
    }
}

/// Resolves the dependencies that a lockfile of `kind` has no entry for, first against
/// its own packages and then from the registry. What that brings in joins the graph,
/// and the edge points at it. `holes` are the edges, as
/// [`LockfileGraph::edges_without_entry`] has them.
///
/// An install does so for Yarn 1, which installs from such a yarn.lock and leaves it as
/// it was, under `--frozen-lockfile` too (measured on 1.22.22; typescript-eslint v6.0.0
/// ships one). A conversion writes the result. What `resolutions` ask for now and the
/// lockfile doesn't have ([`LockfileGraph::unlocked_resolutions`]) is resolved as well.
///
/// `resolver` builds each round's resolver, configured as the caller's own
/// resolve would be (network mode, release age, policy). Returns the graph as
/// the lockfile had it when anything was filled: what the fill brought in was
/// resolved, not locked, and gets a fresh resolve's vetting.
pub async fn fill_missing_entries(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    mut holes: Vec<(String, String, String)>,
    manifest: &aube_manifest::PackageJson,
    resolver: impl Fn() -> miette::Result<aube_resolver::Resolver>,
) -> miette::Result<Option<LockfileGraph>> {
    if holes.is_empty() && graph.unlocked_resolutions.is_empty() {
        return Ok(None);
    }
    let as_locked = graph.clone();
    // One that a package has no entry for either is in the holes too.
    let unlocked = &graph.unlocked_resolutions;
    holes.retain(|(owner, name, _)| {
        let mut unlocked = unlocked.iter().filter(|it| it.name == *name);
        !unlocked.any(|it| it.packages.contains(owner))
    });
    fill_unlocked_resolutions(graph, kind, manifest, &resolver).await?;
    let holes = holes.into_iter().map(|(owner, name, range)| Hole {
        owner: Owner::Package(owner),
        name,
        range,
        is_outside: false,
    });
    fill(graph, kind, holes.collect(), manifest, resolver).await?;
    if let DriftStatus::Stale { reason } = graph.check_required_entries(LockfileKind::Yarn) {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_OUTDATED_LOCKFILE,
            "{} is broken: {reason}",
            kind.filename()
        ));
    }
    Ok(Some(as_locked))
}

/// The part of [`fill_missing_entries`] for `resolutions`. The packages that it replaces go,
/// unless something else has them too.
async fn fill_unlocked_resolutions(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
    resolver: impl Fn() -> miette::Result<aube_resolver::Resolver>,
) -> miette::Result<()> {
    let mut holes = Vec::new();
    for unlocked in std::mem::take(&mut graph.unlocked_resolutions) {
        let projects = unlocked.projects.into_iter().map(Owner::Project);
        let packages = unlocked.packages.into_iter().map(Owner::Package);
        holes.extend(projects.chain(packages).map(|owner| Hole {
            owner,
            name: unlocked.name.clone(),
            range: unlocked.range.clone(),
            is_outside: unlocked.entry.is_none(),
        }));
    }
    if !holes.is_empty() {
        fill(graph, kind, holes, manifest, resolver).await?;
        graph.retain_reached();
    }
    Ok(())
}

/// A dependency to resolve, since the lockfile has no entry for it.
struct Hole {
    owner: Owner,
    name: String,
    range: String,
    /// It does have one, with a version outside the range.
    is_outside: bool,
}

enum Owner {
    /// By path.
    Project(String),
    /// By key.
    Package(String),
}

impl Hole {
    fn is_optional(&self, graph: &LockfileGraph) -> bool {
        match &self.owner {
            Owner::Package(key) => {
                let package = graph.packages.get(key);
                package.is_some_and(|it| it.optional_dependencies.contains_key(&self.name))
            }
            Owner::Project(path) => {
                let mut direct = graph.importers.get(path).into_iter().flatten();
                let own = direct.find(|dep| dep.name == self.name);
                own.is_some_and(|dep| dep.dep_type == aube_lockfile::DepType::Optional)
            }
        }
    }
}

impl std::fmt::Display for Hole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let owner = match &self.owner {
            Owner::Project(path) if path == "." => "package.json",
            Owner::Project(owner) | Owner::Package(owner) => owner,
        };
        write!(f, "{}@{} (from {owner}", self.name, self.range)?;
        if self.is_outside {
            f.write_str(", locked to a version outside the range")?;
        }
        f.write_str(")")
    }
}

async fn fill(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    mut holes: Vec<Hole>,
    manifest: &aube_manifest::PackageJson,
    resolver: impl Fn() -> miette::Result<aube_resolver::Resolver>,
) -> miette::Result<()> {
    while !holes.is_empty() {
        // A resolve takes one range per name; a second range waits for the next.
        let mut wanted: std::collections::BTreeMap<String, (String, bool)> = Default::default();
        let (mut round, mut later) = (Vec::new(), Vec::new());
        for hole in holes {
            let optional = hole.is_optional(graph);
            match wanted.get_mut(&hole.name) {
                Some((range, _)) if *range != hole.range => later.push(hole),
                Some((_, opt)) => {
                    *opt &= optional;
                    round.push(hole);
                }
                None => {
                    wanted.insert(hole.name.clone(), (hole.range.clone(), optional));
                    round.push(hole);
                }
            }
        }
        let mut fill = manifest.clone();
        fill.workspaces = None;
        fill.dev_dependencies.clear();
        fill.peer_dependencies.clear();
        fill.dependencies.clear();
        fill.optional_dependencies.clear();
        for (name, (range, optional)) in wanted {
            let map = if optional {
                &mut fill.optional_dependencies
            } else {
                &mut fill.dependencies
            };
            map.insert(name, range);
        }
        let missing = round
            .iter()
            .map(Hole::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        // What a hole asks for has any override in it by now.
        let resolved = resolver()?
            .with_unfetched_optionals(aube_resolver::UnfetchedOptionals::Ignored)
            .with_overridden_projects(kind != LockfileKind::Yarn)
            .resolve(&fill, Some(&*graph))
            .await
            .map_err(miette::Report::new)
            .wrap_err_with(|| {
                let lockfile = kind.filename();
                format!("{lockfile} has no entry for {missing}, and resolving it failed")
            })?;
        let targets: std::collections::BTreeMap<String, String> = resolved
            .importers
            .get(".")
            .into_iter()
            .flatten()
            .map(|dep| (dep.name.clone(), dep.dep_path.clone()))
            .collect();
        for (key, pkg) in resolved.packages {
            graph.packages.entry(key).or_insert(pkg);
        }
        // The publish times the `defaultTrust` floor's cooling window reads: a
        // new pick with none is refused its build.
        for (key, time) in resolved.times {
            graph.times.entry(key).or_insert(time);
        }
        for hole in round {
            let optional = hole.is_optional(graph);
            let Hole { owner, name, .. } = hole;
            let pkg = match owner {
                Owner::Package(owner) => graph.packages.get_mut(&owner),
                Owner::Project(path) => {
                    let direct = graph.importers.get_mut(&path);
                    let target = targets.get(&name);
                    if let Some(direct) = direct {
                        direct.retain(|dep| dep.name != name || target.is_some() || !optional);
                        let own = direct.iter_mut().find(|dep| dep.name == name);
                        if let Some((dep, target)) = own.zip(target) {
                            dep.dep_path.clone_from(target);
                        }
                    }
                    None
                }
            };
            let Some(pkg) = pkg else {
                continue;
            };
            match targets.get(&name) {
                Some(dep_path) => {
                    let tail = dep_path
                        .strip_prefix(&format!("{name}@"))
                        .unwrap_or(dep_path)
                        .to_string();
                    if optional {
                        pkg.optional_dependencies.insert(name.clone(), tail.clone());
                    }
                    pkg.dependencies.insert(name, tail);
                }
                // One the host cannot install is skipped, as yarn skips it.
                None if optional => {
                    pkg.optional_dependencies.remove(&name);
                    pkg.dependencies.remove(&name);
                }
                None => {}
            }
        }
        holes = later;
    }
    Ok(())
}

/// Fill in what a lockfile of `kind` doesn't record and the `target` it is being
/// converted to does: the same fields, the ranges each package declares, the
/// tarballs' integrity, and where they are. A conversion downloads no packages,
/// so it asks the registry about every one that isn't on disk, as Bun does after
/// migrating a yarn or pnpm lockfile
/// (`fetch_necessary_package_metadata_after_yarn_or_pnpm_migration`).
///
/// Then it goes through what a resolve ends with. An install takes a pnpm-format
/// lockfile for resolved and restores neither the copy that a package has of each peer
/// nor the mark on what only optional dependencies need, without which pnpm 10 installs
/// that for every platform. `per_project` is for a lockfile in each project.
///
/// The overrides it records are those the project's config has for the target, so
/// that config is in place by now.
///
/// A lockfile that lacks an entry its own tool needs is refused, since written out in
/// another format the hole would read as that tool's own. One that tool installs from
/// is filled: Yarn 1 resolves what is missing itself, and npm does without a package
/// that only a workspace member reaches, which no other tool does. The caller has to
/// [`prepare_to_convert`] one with a registry's package in the place of a workspace member.
pub async fn backfill_imported_graph(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    target: LockfileKind,
    project_dir: &Path,
    per_project: bool,
) -> miette::Result<()> {
    let manifest = aube_manifest::PackageJson::from_path(&project_dir.join("package.json"))
        .map_err(miette::Report::new)?;
    if kind != LockfileKind::Yarn
        && let DriftStatus::Stale { reason } = graph.check_required_entries(kind)
    {
        return Err(miette!("{} is broken: {reason}", kind.filename()));
    }
    // The project's lockfile can still be the old one, so the target says how to resolve.
    let resolver = || {
        crate::commands::build_resolver(project_dir, &manifest, Default::default(), None, target)
    };
    if kind == LockfileKind::Yarn {
        fill_unlocked_resolutions(graph, kind, &manifest, resolver).await?;
    }
    if kind == LockfileKind::Bun && target != kind {
        drop_kept_peers(graph, target, project_dir);
    }
    if target == LockfileKind::Bun {
        // Bun installs nothing for a project without a name, and reads no lockfile with one.
        let mut projects = read_projects(project_dir);
        projects.retain(|(importer, own)| {
            importer == "." || own.name.as_ref().is_some_and(|name| !name.is_empty())
        });
        graph.retain_projects(&projects);
    }
    adapt_projects(graph, target, project_dir, project_dir)?;
    keep_strongest_hashes(graph);
    let client = crate::commands::make_client(project_dir);
    if target != LockfileKind::Bun {
        let hosts = crate::commands::with_settings_ctx(project_dir, |ctx| {
            super::settings::resolve_git_shallow_hosts(ctx)
        });
        super::fetch::complete_converted_commits(graph, &client, &hosts).await;
    }
    let packument_cache_dir = crate::commands::packument_cache_dir_for_cwd(project_dir);
    match [kind, target].map(LockfileKind::records_archives_by_version) {
        [false, true] => graph.lock_archives_by_version(|name, address| {
            aube_resolver::archived_version(&client, name, address)
        }),
        [true, false] => graph.lock_archives_by_address(),
        _ => {}
    }
    let lacks_manifests = !graph.records_manifests_for(kind, target);
    let lacks_ranges = target.records_declared_ranges() && !kind.records_declared_ranges();
    let lacks_hashes = target.records_archive_hashes() && !kind.records_archive_hashes();
    let lacks_its_hash = |pkg: &aube_lockfile::LockedPackage| match &pkg.local_source {
        Some(LocalSource::Git(git)) => aube_lockfile::parse_hosted_git(&git.url).is_some(),
        Some(LocalSource::RemoteTarball(archive)) => archive.integrity.is_empty(),
        _ => false,
    };
    let sources = read_sources(graph, &client, project_dir, lacks_hashes, |pkg| {
        lacks_manifests || lacks_ranges || lacks_hashes && lacks_its_hash(pkg)
    })
    .await;
    let extensions = super::settings::recorded_extensions()?;
    if lacks_manifests {
        let set = match graph.records_package_metadata(kind) {
            true => set_manifest_fields,
            false => set_resolved_metadata,
        };
        let set = with_extensions(extensions.as_ref(), set);
        let unread =
            fill_from_every_manifest(graph, target, &sources, &client, project_dir, set).await?;
        warn_of_unread_manifests(&unread);
    }
    // The others keep a commit as they have it.
    let locked = sources.iter().filter(|(_, (source, _))| {
        lacks_hashes || matches!(source, LocalSource::RemoteTarball(archive) if !archive.git_hosted)
    });
    graph.lock_from(locked.map(|(key, (source, _))| (key.clone(), source.clone())));
    graph.unlink_shipped();
    if kind == LockfileKind::YarnBerry {
        drop_yarns_node_gyp(graph, &client, &packument_cache_dir).await;
    }
    super::folders::resolve_folders_and_peers(graph, target, project_dir, &manifest).await?;
    let holes = if kind == LockfileKind::Yarn {
        graph.edges_without_entry()
    } else {
        graph.required_edges_without_entry(false, |_, _| true)
    };
    fill_missing_entries(graph, kind, holes, &manifest, resolver).await?;
    fill_missing_optionals(graph, kind, &manifest, resolver).await;
    if target == LockfileKind::Bun {
        graph.drop_what_optional_peers_hold();
    }
    aube_resolver::refuse_locked_git_workspace_names(graph, project_dir)?;
    let projects = read_projects(project_dir);
    resolver_for(project_dir, target)?.record_sections(graph, target, &projects);
    record_overrides(graph, target, project_dir, project_dir)?;
    crate::patches::complete_recorded_patches(project_dir, graph, target);
    if target.records_declared_ranges() {
        if lacks_ranges {
            let set = with_extensions(extensions.as_ref(), set_declared_ranges);
            for (key, (_, manifest)) in &sources {
                if let Some(pkg) = graph.packages.get_mut(key) {
                    set(pkg, manifest);
                }
            }
            fill_declared_ranges(graph, &client, &packument_cache_dir, project_dir, set).await?;
        }
        graph.pin_excluded_versions();
    }
    fill_integrity_from_registry(graph, &client, &packument_cache_dir, project_dir).await?;
    if target.records_tarball_url() {
        crate::commands::record_tarball_urls(&client, graph);
    } else {
        // As a resolve has it, by the project's registries. The readers don't know those.
        leave_mirrors(graph, &client, &packument_cache_dir, project_dir).await?;
        for pkg in graph.packages.values_mut() {
            pkg.force_tarball_url |= is_from_another_registry(pkg, &client);
        }
    }
    // npm's lockfile and Bun's have each package at a place where it finds its peers. Yarn's
    // doesn't say which they are.
    let is_from_yarn = matches!(kind, LockfileKind::Yarn | LockfileKind::YarnBerry);
    let has_places = target.is_npm() || target == LockfileKind::Bun;
    if target.records_peer_contexts() || (is_from_yarn && has_places) {
        let read = std::mem::take(graph);
        *graph = aube_resolver::peer_pass_for_import(read, kind, target, project_dir, per_project);
    }
    if !kind.records_peer_contexts() {
        crate::commands::prepare_resolved_graph_for_lockfile_write(graph);
    }
    Ok(())
}

/// Whether a lockfile has to tell where the archive of `package` is, since the project's
/// configuration names another registry for it.
fn is_from_another_registry(
    package: &aube_lockfile::LockedPackage,
    client: &aube_registry::client::RegistryClient,
) -> bool {
    let address = package.tarball_url.as_deref();
    let address = address.filter(|address| aube_lockfile::is_outside_npm_registry(address));
    package.local_source.is_none() && client.is_pinned_elsewhere(package.registry_name(), address)
}

/// Take each archive from the project's own registry if that has the same one, by its hash. The
/// lockfile then names a mirror, which a resolve doesn't. pnpm 11 and later refuse an address
/// that isn't the registry's: `ERR_PNPM_TARBALL_URL_MISMATCH`.
async fn leave_mirrors(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    project_dir: &Path,
) -> miette::Result<()> {
    let is_mirrored = |pkg: &aube_lockfile::LockedPackage| {
        let in_named_registry = |address: &String| {
            client
                .named_registry_of(pkg.registry_name(), address)
                .is_some()
        };
        is_from_another_registry(pkg, client)
            && !pkg.tarball_url.as_ref().is_some_and(in_named_registry)
    };
    let packages = graph.packages.iter();
    let keys: Vec<String> = packages
        .filter(|(_, pkg)| pkg.integrity.is_some() && is_mirrored(pkg))
        .map(|(key, _)| key.clone())
        .collect();
    let Some(first) = keys.first().and_then(|key| graph.packages.get(key)) else {
        return Ok(());
    };
    if registry_answers(first, client, packument_cache_dir, project_dir).await? {
        let set = |pkg: &mut aube_lockfile::LockedPackage,
                   meta: &aube_registry::VersionMetadata| {
            let Some(dist) = &meta.dist else {
                return;
            };
            let shasum = dist.shasum.as_deref().and_then(aube_store::shasum_to_sri);
            if [&dist.integrity, &shasum].contains(&&pkg.integrity) {
                pkg.tarball_url = Some(dist.tarball.clone());
            }
        };
        let cache = packument_cache_dir;
        for_each_locked_version(graph, keys, client, cache, |_| false, set).await;
    }
    Ok(())
}

/// Keep the one hash of each archive that an install checks. npm and Yarn 1 write several into
/// one field, which pnpm can't read: it stops with `ERR_PNPM_TARBALL_EXTRACT`.
fn keep_strongest_hashes(graph: &mut LockfileGraph) {
    for pkg in graph.packages.values_mut() {
        let of_source = match &mut pkg.local_source {
            Some(LocalSource::RemoteTarball(archive)) => Some(&mut archive.integrity),
            _ => None,
        };
        for integrity in pkg.integrity.iter_mut().chain(of_source) {
            if let Some(hash) = aube_store::strongest_hash(integrity) {
                *integrity = hash.to_string();
            }
        }
    }
}

/// Add the optional packages that npm's lockfile lacks to one that is converted: no other
/// lockfile tells later that something is missing. It stays as it is if they can't be had.
async fn fill_missing_optionals(
    graph: &mut LockfileGraph,
    kind: LockfileKind,
    manifest: &aube_manifest::PackageJson,
    resolver: impl Fn() -> miette::Result<aube_resolver::Resolver>,
) {
    let missing = aube_resolver::missing_optionals(graph);
    if missing.is_empty() {
        return;
    }
    let mut filled = graph.clone();
    let mut holes = Vec::new();
    for missing in missing {
        let (key, name, range) = (missing.package, missing.name, missing.range);
        let package = filled.packages.get_mut(&key);
        let Some(package) = package.filter(|it| !it.dependencies.contains_key(&name)) else {
            continue;
        };
        // `blockExoticSubdeps` leaves such a one out, and here it would pass for the project's.
        if aube_resolver::is_non_registry_specifier(&range) {
            continue;
        }
        for edges in [
            &mut package.dependencies,
            &mut package.optional_dependencies,
        ] {
            edges.insert(name.clone(), range.clone());
        }
        holes.push((key, name, range));
    }
    match fill_missing_entries(&mut filled, kind, holes, manifest, resolver).await {
        Ok(_) => *graph = filled,
        Err(error) => tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_OPTIONAL_NOT_IN_LOCKFILE,
            "{} lacks optional packages that are not added now: {error}",
            kind.filename()
        ),
    }
}

/// Drop the dependency on `node-gyp@latest` that Yarn 2 and later give a package whose
/// scripts run it. `yarn.lock` lists it among the package's own, so the registry has to say
/// which it is. No other package manager has it, and `npm ci` refuses the lockfile once the
/// tag has moved on.
async fn drop_yarns_node_gyp(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
) {
    const NODE_GYP: &str = "node-gyp";
    let packages = graph.packages.iter();
    let with_it = packages.filter(|(_, pkg)| {
        let range = pkg.declared_dependencies.get(NODE_GYP);
        pkg.local_source.is_none() && range.is_some_and(|range| range == "latest")
    });
    let with_it: Vec<String> = with_it.map(|(key, _)| key.clone()).collect();
    if with_it.is_empty() {
        return;
    }
    let set = |pkg: &mut aube_lockfile::LockedPackage, own: &aube_resolver::LocalManifest| {
        let own = [&own.dependencies, &own.optional_dependencies];
        if !own.iter().any(|section| section.contains_key(NODE_GYP)) {
            pkg.declared_dependencies.remove(NODE_GYP);
            pkg.dependencies.remove(NODE_GYP);
        }
    };
    let cache = packument_cache_dir;
    fill_from_registry_manifests(graph, with_it, client, cache, |_| false, set).await;
    graph.retain_reached();
}

/// Drop the optional peers of a project that only Bun goes on installing, unless `target`
/// has them too: pnpm installs one that has a range. A frozen install refuses a lockfile
/// with one that the project doesn't ask for.
fn drop_kept_peers(graph: &mut LockfileGraph, target: LockfileKind, project_dir: &Path) {
    let mut dropped = false;
    for (importer, rows) in &mut graph.importers {
        let manifest = project_dir.join(importer).join("package.json");
        let Ok(manifest) = aube_manifest::PackageJson::from_path(&manifest) else {
            continue;
        };
        rows.retain(|row| {
            let keep = manifest.own_optional_peer(&row.name).is_none()
                || target.records_optional_importer_peers()
                    && manifest.peer_dependencies.contains_key(&row.name);
            dropped |= !keep;
            keep
        });
    }
    if dropped {
        graph.retain_reached();
    }
}

/// A resolver with what the project at `project_dir` configures for `target`.
fn resolver_for(
    project_dir: &Path,
    target: LockfileKind,
) -> miette::Result<aube_resolver::Resolver> {
    let manifest = aube_manifest::PackageJson::from_path(&project_dir.join("package.json"))
        .map_err(miette::Report::new)?;
    let catalogs = crate::commands::discover_catalogs(project_dir)?;
    crate::commands::build_resolver(project_dir, &manifest, catalogs, None, target)
}

/// Record in `graph` the overrides that the config of the project at `project_dir` has
/// for a `target` lockfile, and warn of those that its versions don't follow. `dir` is
/// the lockfile's: a workspace may keep one for each of its projects.
pub fn record_overrides(
    graph: &mut LockfileGraph,
    target: LockfileKind,
    project_dir: &Path,
    dir: &Path,
) -> miette::Result<()> {
    let own = super::workspace::into_workspace_frame(graph, project_dir, dir)?;
    let read = |dir: &Path| aube_manifest::PackageJson::from_path(&dir.join("package.json"));
    let importers = graph.importers.keys().filter_map(|importer| {
        let own = read(&project_dir.join(importer)).ok()?;
        Some((importer.clone(), own))
    });
    let projects: Vec<_> = importers.collect();
    let unmet = resolver_for(project_dir, target)?.record_overrides(graph, target, &projects);
    super::workspace::into_project_frame(graph, project_dir, &own);
    if !unmet.is_empty() {
        let unmet: Vec<&str> = unmet.iter().map(String::as_str).collect();
        let of = match own.as_str() {
            "." => String::new(),
            own => format!(" of {own}"),
        };
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
            "the lockfile{of} has other versions than these overrides ask for: {}. \
             `{} --no-frozen-lockfile` applies them",
            first_few(&unmet),
            aube_util::cmd("install"),
        );
    }
    Ok(())
}

/// The ranges every package declares, which `set` takes from its own manifest. A package
/// without one keeps the versions it got, and its peers count as its dependencies.
async fn fill_declared_ranges(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    project_dir: &Path,
    set: impl Fn(&mut aube_lockfile::LockedPackage, &aube_resolver::LocalManifest) + Sync,
) -> miette::Result<()> {
    let store = crate::commands::open_store_for_maintenance(project_dir)?;
    let missing = fill_from_manifests_on_disk(graph, &store, project_dir, &set);
    let Some(first) = missing.first().and_then(|key| graph.packages.get(key)) else {
        return Ok(());
    };
    if registry_answers(first, client, packument_cache_dir, project_dir).await? {
        let cache = packument_cache_dir;
        fill_from_registry_manifests(graph, missing, client, cache, |_| false, set).await;
    }
    let unread = |pkg: &aube_lockfile::LockedPackage| {
        pkg.local_source.is_none() && !pkg.declared_dependencies_known
    };
    let packages = graph.packages.iter();
    let unread: Vec<&str> = packages
        .filter(|(_, pkg)| unread(pkg))
        .map(|(key, _)| key.as_str())
        .collect();
    if !unread.is_empty() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
            "could not read what {} packages declare, so the converted lockfile lists the exact \
             versions they got, their peers included: {}",
            unread.len(),
            first_few(&unread),
        );
    }
    Ok(())
}

/// The integrity of every registry package without one. pnpm can't read an
/// entry that has none. Yarn 2 and later never record it, and npm leaves it out
/// of some entries (npm/cli#4263). With it comes the address of an archive that
/// is not where a registry has it by default.
async fn fill_integrity_from_registry(
    graph: &mut LockfileGraph,
    client: &aube_registry::client::RegistryClient,
    packument_cache_dir: &Path,
    project_dir: &Path,
) -> miette::Result<()> {
    let unpinned =
        |pkg: &aube_lockfile::LockedPackage| pkg.local_source.is_none() && pkg.integrity.is_none();
    let mut keys: Vec<String> = graph
        .packages
        .iter()
        .filter(|(_, pkg)| unpinned(pkg))
        .map(|(key, _)| key.clone())
        .collect();
    let Some(first) = keys.first().and_then(|key| graph.packages.get(key)) else {
        return Ok(());
    };
    if !registry_answers(first, client, packument_cache_dir, project_dir).await? {
        keys.clear();
    }
    let set = |pkg: &mut aube_lockfile::LockedPackage, meta: &aube_registry::VersionMetadata| {
        let (name, version) = (pkg.registry_name(), &pkg.version);
        if let (Some(dist), Some(_)) = (&meta.dist, &pkg.yarn_archive_url)
            && aube_lockfile::registry_tarball_url_is_not_derivable(name, version, &dist.tarball)
        {
            pkg.tarball_url = Some(dist.tarball.clone());
        }
        // A custom archive URL isn't necessarily what the registry serves.
        if let Some(dist) = &meta.dist
            && pkg
                .tarball_url
                .as_ref()
                .is_none_or(|url| client.locked_tarball_url(url) == dist.tarball)
        {
            let shasum = dist.shasum.as_deref();
            pkg.integrity = dist
                .integrity
                .clone()
                .or_else(|| shasum.and_then(aube_store::shasum_to_sri));
        }
    };
    for_each_locked_version(graph, keys, client, packument_cache_dir, |_| false, set).await;
    let unpinned: Vec<&str> = graph
        .packages
        .iter()
        .filter(|(_, pkg)| unpinned(pkg))
        .map(|(key, _)| key.as_str())
        .collect();
    if !unpinned.is_empty() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
            "no integrity found for {} packages, so the converted lockfile has none for them: {}",
            unpinned.len(),
            first_few(&unpinned),
        );
    }
    Ok(())
}

pub(super) fn first_few(keys: &[&str]) -> String {
    let more = if keys.len() > 3 { ", …" } else { "" };
    format!("{}{more}", keys[..keys.len().min(3)].join(", "))
}

/// The registry packages an optional edge of `graph` leads to.
fn optional_targets(graph: &LockfileGraph) -> std::collections::BTreeSet<String> {
    let mut targets: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for deps in graph.importers.values() {
        for dep in deps {
            if dep.dep_type == aube_lockfile::DepType::Optional {
                targets.insert(dep.dep_path.clone());
            }
        }
    }
    for pkg in graph.packages.values() {
        for (name, tail) in &pkg.optional_dependencies {
            if let Some(key) =
                aube_lockfile::resolve_dep_edge(name, tail, |k| graph.packages.contains_key(k))
            {
                targets.insert(key);
            }
        }
    }
    targets.retain(|key| {
        graph
            .packages
            .get(key)
            .is_some_and(|pkg| pkg.local_source.is_none())
    });
    targets
}

/// Drop the optional edges of a graph without package metadata to packages an offline
/// install can't get, with one warning, as npm and yarn skip an optional dependency
/// they cannot get. A required path to one still fails. Returns whether any
/// edge was dropped.
pub(super) fn drop_unavailable_optionals(
    graph: &mut LockfileGraph,
    store: &aube_store::Store,
    project_dir: &Path,
    supported: &aube_resolver::SupportedArchitectures,
) -> bool {
    let targets = optional_targets(graph);
    let read_keys = StoreReadKeys::new(project_dir, graph);
    let unavailable: std::collections::BTreeSet<String> = targets
        .into_iter()
        .filter(|key| {
            let pkg = &graph.packages[key];
            aube_resolver::is_supported(&pkg.os, &pkg.cpu, &pkg.libc, supported)
                && read_keys.get(pkg).is_none_or(|key| {
                    store
                        .load_index(pkg.registry_name(), &pkg.version, Some(&key))
                        .is_none()
                })
        })
        .collect();
    if unavailable.is_empty() {
        return false;
    }
    // One line, not one per package: a single native package can carry two
    // dozen bindings, all of which can land here offline.
    let mut names: Vec<&str> = unavailable.iter().map(String::as_str).collect();
    let more = names.len().saturating_sub(3);
    names.truncate(3);
    tracing::warn!(
        code = aube_codes::warnings::WARN_AUBE_SKIPPED_OPTIONAL_OFFLINE,
        "skipping {} optional dependencies that are not in the store (offline): {}{}",
        unavailable.len(),
        names.join(", "),
        if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        },
    );
    for deps in graph.importers.values_mut() {
        deps.retain(|dep| {
            dep.dep_type != aube_lockfile::DepType::Optional || !unavailable.contains(&dep.dep_path)
        });
    }
    let package_keys: std::collections::BTreeSet<String> = graph.packages.keys().cloned().collect();
    for pkg in graph.packages.values_mut() {
        let dropped: Vec<String> = pkg
            .optional_dependencies
            .iter()
            .filter(|(name, tail)| {
                aube_lockfile::resolve_dep_edge(name, tail, |k| package_keys.contains(k))
                    .is_some_and(|key| unavailable.contains(&key))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in dropped {
            pkg.optional_dependencies.remove(&name);
            pkg.dependencies.remove(&name);
        }
    }
    // The peer pass binds a missing peer to any package in the graph.
    *graph = graph.filter_deps(|_| true);
    true
}

/// Whether registry metadata describes the tarball the lockfile pins: the
/// same SRI integrity, or a legacy `shasum` matching a `sha1-` one. A lock
/// entry with no integrity (an old `resolved "…tgz#<sha1>"` line) and no
/// custom tarball URL is fetched from this same registry by name and
/// version, so its metadata is the artifact's own.
fn describes_locked_artifact(
    meta: &aube_registry::VersionMetadata,
    pkg: &aube_lockfile::LockedPackage,
) -> bool {
    let Some(locked) = pkg.integrity.as_deref() else {
        return pkg.tarball_url.is_none();
    };
    let Some(dist) = meta.dist.as_ref() else {
        return false;
    };
    dist.integrity.as_deref() == Some(locked)
        || dist
            .shasum
            .as_deref()
            .and_then(aube_store::shasum_to_sri)
            .is_some_and(|sri| sri == locked)
}

/// The store key the fetch phase reads a package under: the locked SRI, or
/// for a lock entry without one, the sha512 bound to its registry tarball URL.
struct StoreReadKeys(std::collections::BTreeMap<String, String>);

impl StoreReadKeys {
    fn new(project_dir: &Path, graph: &LockfileGraph) -> Self {
        let registry = graph.packages.values().filter(|p| p.local_source.is_none());
        Self(crate::state::read_no_integrity_index_for(
            project_dir,
            registry,
        ))
    }

    fn get(&self, pkg: &aube_lockfile::LockedPackage) -> Option<String> {
        pkg.integrity
            .clone()
            .or_else(|| self.0.get(&pkg.registry_key()).cloned())
    }
}

/// A package's own `package.json`, from the store.
fn stored_manifest(
    store: &aube_store::Store,
    pkg: &aube_lockfile::LockedPackage,
    read_keys: &StoreReadKeys,
) -> Option<aube_resolver::LocalManifest> {
    let key = read_keys.get(pkg)?;
    let index = store.load_index(pkg.registry_name(), &pkg.version, Some(&key))?;
    let manifest =
        aube_manifest::PackageJson::from_path(&index.get("package.json")?.store_path).ok()?;
    Some(aube_resolver::LocalManifest::from_package_json(manifest))
}

/// The graph an install links, from the one its lockfile was read as:
/// resolves the peers of a format that records no peer contexts, with the
/// repairs `package_extensions` make. `filter` runs between the hoist and the
/// peer-context pass.
pub(super) fn resolve_lockfile_graph(
    mut graph: LockfileGraph,
    kind: LockfileKind,
    project_dir: &Path,
    settings_ctx: &aube_settings::ResolveCtx<'_>,
    package_extensions: &[aube_resolver::PackageExtension],
    mut filter: impl FnMut(&mut LockfileGraph),
) -> LockfileGraph {
    // npm, yarn and bun lockfiles serialize a flat, pre-hoisted tree and rely
    // on Node's upward `node_modules/` walk to find peers, which the isolated
    // virtual store breaks: a peer-dependent package (`@tanstack/devtools-vite`
    // peering on `vite`) would install with no sibling link. `aube-lock.yaml`
    // and `pnpm-lock.yaml` already carry the contexts, and running the pass
    // again would double-suffix every key.
    if kind.records_peer_contexts() {
        filter(&mut graph);
        return graph;
    }
    // npm's `legacy-peer-deps`: no edge leads to a peer, and what only a peer reached in
    // a lockfile made without the setting isn't installed, as with `npm ci`.
    if kind.is_npm() && aube_util::engine_context().legacy_peer_deps {
        aube_resolver::repair_lockfile_peers(&mut graph, package_extensions);
        filter(&mut graph);
        graph.retain_reached();
        return graph;
    }
    let peer_options = aube_resolver::PeerContextOptions {
        dedupe_peer_dependents: super::settings::resolve_dedupe_peer_dependents(settings_ctx),
        dedupe_peers: super::settings::resolve_dedupe_peers(settings_ctx),
        resolve_from_workspace_root: super::settings::resolve_peers_from_workspace_root(
            settings_ctx,
        ),
        peers_suffix_max_length: super::settings::resolve_peers_suffix_max_length(settings_ctx),
        hoisting: aube_util::engine_context().peer_hoisting,
        auto_install_peers: super::settings::resolve_auto_install_peers(settings_ctx),
        parent_replaces_dependency: kind == LockfileKind::YarnBerry,
        ..Default::default()
    };
    let start = std::time::Instant::now();
    let graph = aube_resolver::resolve_lockfile_peers(
        graph,
        project_dir,
        &peer_options,
        super::settings::resolve_lockfile_per_project(settings_ctx),
        package_extensions,
        filter,
    );
    tracing::debug!(
        "peer-context pass (lockfile={:?}) {} packages in {:.1?}",
        kind,
        graph.packages.len(),
        start.elapsed()
    );
    graph
}

pub(super) fn lockfile_source_label(kind: LockfileKind) -> &'static str {
    match kind {
        LockfileKind::Aube => "Lockfile",
        LockfileKind::Pnpm => "pnpm-lock.yaml",
        LockfileKind::Yarn | LockfileKind::YarnBerry => "yarn.lock",
        LockfileKind::Npm => "package-lock.json",
        LockfileKind::NpmShrinkwrap => "npm-shrinkwrap.json",
        LockfileKind::Bun => "bun.lock",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pnpmfile::LockfileChecksum;

    const NO_HOOKS: LockfileChecksum = LockfileChecksum::Expected(None);

    #[test]
    fn each_package_manager_checks_the_projects_its_lockfile_links() {
        let named = |checks: LinkChecks| {
            let mut found = Vec::new();
            let mut add = |kind: &str, version: bool, name: bool| match (version, name) {
                (true, true) => found.push(kind.to_string()),
                (true, false) => found.push(format!("{kind} version")),
                (false, true) => found.push(format!("{kind} name")),
                (false, false) => {}
            };
            for (kind, of) in [("plain", checks.plain), ("workspace", checks.workspace)] {
                add(kind, of.version, of.name);
            }
            for (kind, of) in [
                ("no catalog", checks.catalog),
                ("no root", checks.root),
                ("no peer", checks.peer),
            ] {
                add(kind, !of.version, !of.name);
            }
            found.extend(checks.gone.then(|| "gone".to_string()));
            found.extend(checks.unlisted.then(|| "unlisted".to_string()));
            found.extend(checks.unlinked.then(|| "unlinked".to_string()));
            found.join(", ")
        };
        let all = "plain, workspace, gone, unlisted";
        let bun = "plain, workspace, no catalog version, no peer version, gone, unlisted";
        let before_12 = "plain version, gone, unlisted";
        let pnpm_11 = "plain version, gone, unlisted, unlinked";
        for (package_manager, frozen, plain) in [
            (
                "npm",
                "plain, workspace, no root version",
                "plain, workspace, no root version, gone, unlisted",
            ),
            ("bun", bun, bun),
            ("nub", "plain, workspace", all),
            ("pnpm", "no catalog", before_12),
            ("pnpm 10.34.10", "no catalog", before_12),
            ("pnpm 11.27.1", "no catalog", pnpm_11),
            (
                "pnpm 11.28.0",
                "plain version, workspace version, no catalog, no peer, gone, unlinked",
                pnpm_11,
            ),
            (
                "pnpm 12.14.0",
                "no catalog",
                "plain version, no catalog, gone, unlisted",
            ),
            (
                "pnpm 12.15.0",
                "workspace, no catalog",
                "plain version, workspace, no catalog, gone, unlisted",
            ),
            (
                "pnpm 12.19.0",
                "plain, workspace, no catalog",
                "plain, workspace, no catalog, gone, unlisted",
            ),
        ] {
            let pnpm = package_manager.strip_prefix("pnpm ");
            let ctx = EngineContext {
                declared_pnpm: pnpm.and_then(aube_semver::Range::parse),
                member_pick: match pnpm.and_then(|it| it.split('.').next()) {
                    Some("12") => MemberPick::Pnpm12,
                    Some("11") => MemberPick::Pnpm11,
                    _ => MemberPick::Pnpm10,
                },
                ..Default::default()
            };
            let kind = match package_manager {
                "npm" => LockfileKind::Npm,
                "bun" => LockfileKind::Bun,
                "nub" => LockfileKind::Aube,
                _ => LockfileKind::Pnpm,
            };
            let of = |ranges, frozen| named(link_checks(&ctx, kind, ranges, frozen));
            assert_eq!(
                of(PlainRanges::Projects, true),
                frozen,
                "{package_manager}, frozen"
            );
            assert_eq!(of(PlainRanges::Projects, false), plain, "{package_manager}");
            // Without `linkWorkspacePackages`, the registry's package is the right one.
            for frozen in [true, false] {
                let found = of(PlainRanges::Registry, frozen);
                assert!(!found.contains("unlinked"), "{package_manager}: {found}");
            }
        }
    }

    fn hash_of(text: &str) -> aube_lockfile::pnpm::RecordedHash {
        aube_lockfile::pnpm::patch_hash(text)
    }

    fn extensions(text: Option<&str>) -> ProjectExtensions<'static> {
        ProjectExtensions {
            checksum: text.map(hash_of),
            entries: Vec::new(),
        }
    }

    fn graph_with_checksum(text: Option<&str>) -> (LockfileGraph, LockfileKind) {
        let graph = LockfileGraph {
            package_extensions_checksum: text.map(|text| hash_of(text).written().to_string()),
            ..Default::default()
        };
        (graph, LockfileKind::Aube)
    }

    /// Whether a resolve that starts from `locked` reads its manifests again. The versions
    /// are the resolver's to keep either way.
    fn reads_all(
        locked: &(LockfileGraph, LockfileKind),
        extensions: Option<&ProjectExtensions<'_>>,
        hooks: &LockfileChecksum,
    ) -> bool {
        let (locked, settings) = (Some(locked), Default::default());
        let mode = FrozenMode::Prefer;
        let start = ResolveStart::new(locked, mode, false, extensions, hooks, &settings);
        assert!(start.graph.is_some());
        start.reads == LockedReads::All
    }

    #[test]
    fn an_edit_of_the_package_extensions_reads_the_manifests_again() {
        for (written, now, expected) in [
            (Some("old"), Some("edited"), true),
            (None, Some("first"), true),
            (Some("same"), Some("same"), false),
            (None, None, false),
        ] {
            let locked = graph_with_checksum(written);
            let reads = reads_all(&locked, Some(&extensions(now)), &NO_HOOKS);
            assert_eq!(reads, expected, "{written:?} -> {now:?}");
        }
        // Without the check of the extensions nothing is out of date.
        let locked = graph_with_checksum(Some("written"));
        assert!(!reads_all(&locked, None, &NO_HOOKS));
    }

    /// An npm lockfile records no checksum, so an extension counts as applied once the
    /// entry it extends declares what it adds.
    #[test]
    fn an_extension_that_an_npm_lockfile_was_written_with_reads_nothing_again() {
        let entries = [aube_resolver::PackageExtension {
            selector: "host@^1".to_string(),
            dependencies: [("extra".to_string(), "^1.0.0".to_string())].into(),
            ..Default::default()
        }];
        let own = ProjectExtensions {
            checksum: Some(hash_of("extensions")),
            entries: entries.iter().collect(),
        };
        let reads = |version: &str, dependency: &str| {
            let host = aube_lockfile::LockedPackage {
                name: "host".to_string(),
                version: version.to_string(),
                declared_dependencies: [(dependency.to_string(), "^1.0.0".to_string())].into(),
                ..Default::default()
            };
            let locked = LockfileGraph {
                packages: [(format!("host@{version}"), host)].into(),
                ..Default::default()
            };
            reads_all(&(locked, LockfileKind::Npm), Some(&own), &NO_HOOKS)
        };
        assert!(!reads("1.2.0", "extra"));
        assert!(reads("1.2.0", "other"), "the entry predates the extension");
        assert!(
            !reads("2.0.0", "other"),
            "the extension selects another version"
        );
    }

    /// A `readPackage` hook reaches every manifest. A run that leaves the recorded checksum
    /// standing (pnpm 11's `ignorePnpmfile`) reads none again.
    #[test]
    fn a_changed_pnpmfile_reads_the_manifests_again() {
        let locked = (
            LockfileGraph {
                pnpmfile_checksum: Some(hash_of("old hooks").written().to_string()),
                ..Default::default()
            },
            LockfileKind::Pnpm,
        );
        let reads = |expected: &LockfileChecksum| reads_all(&locked, None, expected);
        let hooks = |text: &str| LockfileChecksum::Expected(Some(hash_of(text)));
        assert!(reads(&hooks("new hooks")));
        assert!(reads(&NO_HOOKS), "a removed pnpmfile is a change too");
        assert!(!reads(&hooks("old hooks")));
        assert!(!reads(&LockfileChecksum::Unchecked));
    }

    /// It adds peers to the manifests. Only a lockfile that lists its settings says what it
    /// was written with.
    #[test]
    fn a_switch_of_add_missing_peer_types_reads_the_manifests_again() {
        for (kind, expected) in [(LockfileKind::Pnpm, true), (LockfileKind::Npm, false)] {
            let locked = (LockfileGraph::default(), kind);
            let settings = aube_lockfile::LockfileSettings {
                add_missing_peer_types: true,
                ..Default::default()
            };
            let mode = FrozenMode::Prefer;
            let start = ResolveStart::new(Some(&locked), mode, false, None, &NO_HOOKS, &settings);
            assert_eq!(start.reads == LockedReads::All, expected, "{kind:?}");
        }
    }
}
