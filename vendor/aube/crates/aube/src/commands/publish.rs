//! `aube publish` — upload the current project's tarball to a registry.
//!
//! Builds the same in-memory archive as `aube pack`, then issues an npm
//! PUT request to `{registry}/{name}`. The body shape matches what npm and
//! pnpm produce: a single-version packument containing the manifest under
//! `versions.<v>`, a `dist-tags` map, and the tarball base64-encoded under
//! `_attachments`. The registry stores the tarball at the URL named in
//! `versions.<v>.dist.tarball` and indexes it by `shasum` (SHA-1 hex) and
//! `integrity` (SHA-512 SRI) exactly like `npm publish`.
//!
//! Auth and per-registry TLS come from `.npmrc` via `RegistryClient`, so
//! `aube login` and pre-existing per-registry auth entries both work.
//! [`publish_registry`] decides which registry a package goes to.
//!
//! This cut implements the P1 subset from `CLI_SPEC.md`:
//! `--tag`, `--access`, `--dry-run`, `--registry`, `--otp`, `--no-git-checks`,
//! `--force`, `--provenance`, plus workspace fanout via the global
//! `-r` / `--filter`.
//!
//! Workspace fanout (`-r` / `-F`) discovers packages from
//! `pnpm-workspace.yaml`, skips any with `"private": true`, optionally
//! narrows by exact `--filter=<name>` matches (repeatable), and for each
//! survivor checks whether `name@version` already exists on the target
//! registry. Matches are silently skipped so `aube -r publish` is
//! re-runnable after a partial success — this matches pnpm's
//! "publish what's changed" semantics without the git-diff dance.
//! `--force` bypasses both the per-package skip and the single-package
//! "already published" error, leaving the registry itself to decide
//! whether a republish is allowed.

use crate::commands::exportable_manifest::{
    ensure_registry_address, publish_registry, published_name,
};
use crate::commands::pack::{
    BuiltArchive, Purpose, build_archive_with_package_json, tarball_filename,
};
use crate::commands::{LifecycleScripts, encode_package_name, ensure_registry_auth_for_package};
use crate::diagnostic::IntoDiagnostic;
use aube_manifest::PackageJson;
use aube_registry::client::RegistryClient;
use aube_registry::config::{NpmConfig, normalize_registry_url_pub};
use base64::Engine;
use miette::{Context, miette};
use reqwest::Url;
use serde::Deserialize;
use sha2::Digest as _;
use sha2::Sha512;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, usage_rs::Args)]
pub struct PublishArgs {
    /// Tarball or directory to publish. Defaults to the current package.
    #[usage(arg, name = "TARBALL|FOLDER")]
    pub package: Option<PathBuf>,
    /// Who can install a scoped package: `public` or `restricted`.
    ///
    /// Sent as the `access` field in the publish body; scoped
    /// packages default to `restricted` on the registry side, so
    /// pass `--access=public` to make a new scoped package
    /// world-readable.
    #[usage(long, value_name = "LEVEL")]
    pub access: Option<String>,
    /// Print what would be published without uploading it.
    #[usage(long)]
    pub dry_run: bool,
    /// Publish over an existing version, if the registry allows it.
    ///
    /// By default `aube publish` issues a GET before the PUT and
    /// refuses to proceed when the version exists, surfacing a clear
    /// error instead of relying on the registry to return 409. In
    /// `--recursive` / `--filter` mode, `--force` overrides the
    /// silent "already-published" skip so every selected workspace
    /// package is re-PUT. The registry must still accept the
    /// republish — npm's public registry rejects re-publishes
    /// outright; Verdaccio and most private mirrors allow them.
    #[usage(long)]
    pub force: bool,
    /// Skip publish lifecycle scripts.
    ///
    /// Suppresses `prepublishOnly`, `prepublish`, `prepack`, `prepare`,
    /// `postpack`, `publish`, and `postpublish` scripts for this
    /// publish.
    #[usage(long, value_name = "BOOL", require_equals, default_missing = "true")]
    pub ignore_scripts: Option<bool>,
    /// Print JSON.
    ///
    /// Output matches `npm publish --json` / `pnpm publish --json`; recursive multi-package publishes emit an array.
    #[usage(long)]
    pub json: bool,
    /// Publish even with uncommitted changes or from another branch.
    ///
    /// When unset, aube refuses to publish from a dirty git checkout
    /// (uncommitted tracked changes) or from a detached / non-release
    /// branch.
    #[usage(long)]
    pub no_git_checks: bool,
    /// One-time password for two-factor authentication.
    ///
    /// Sent verbatim as the `npm-otp` header.
    #[usage(long, value_name = "CODE")]
    pub otp: Option<String>,
    /// Attach a signed provenance statement. Works only in CI.
    ///
    /// Requires an OIDC-capable CI environment (GitHub Actions with
    /// `id-token: write`, GitLab CI, Buildkite, or CircleCI) — aube
    /// signs via the Sigstore public-good instance (Fulcio + Rekor)
    /// and attaches the resulting bundle so registries that honor
    /// npm's provenance protocol light up the "provenance" badge on
    /// the published version.
    #[usage(long)]
    pub provenance: bool,
    /// Dist-tag to publish under. Defaults to `latest` unless the project sets one.
    ///
    /// A project sets it with `publishConfig.tag` in `package.json`, or with
    /// the `tag` setting.
    #[usage(long, value_name = "TAG")]
    pub tag: Option<String>,
    #[usage(flatten)]
    pub network: crate::cli_args::NetworkArgs,
}

pub async fn run(
    args: PublishArgs,
    filter: aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    args.network.install_overrides();

    if !filter.is_empty() {
        if args.package.is_some() {
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_RECURSIVE_NOT_SUPPORTED,
                "{}: an explicit tarball or folder cannot be combined with --recursive or --filter",
                aube_util::cmd("publish")
            ));
        }
        let project_root = crate::dirs::project_root()?;
        if !args.no_git_checks {
            enforce_git_checks(&project_root)?;
        }
        return run_recursive(&project_root, &args, &filter).await;
    }

    let invocation_cwd = crate::dirs::cwd()?;
    let package = args.package.as_deref();
    let source = match package {
        Some(path) => {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                invocation_cwd.join(path)
            }
        }
        None => crate::dirs::project_root()?,
    };

    if source.is_dir() {
        if !args.no_git_checks {
            enforce_git_checks(&source)?;
        }
        let config_root = config_root(&source)?;
        let config = super::load_npm_config(&config_root);
        let policy = super::resolve_fetch_policy(&config_root);
        let client = RegistryClient::from_config_with_policy(config.clone(), policy);
        let tag = default_tag(&config_root);
        let outcome = publish_one(&source, &config, &tag, &client, &args, false).await?;
        emit_outcome(&outcome, args.json)?;
        return Ok(());
    }

    if !source.is_file() {
        return Err(miette!(
            code = aube_codes::errors::ERR_AUBE_PUBLISH_SOURCE_NOT_FOUND,
            "publish source does not exist: {}",
            source.display()
        ));
    }

    let config_root = crate::dirs::project_root_or_cwd()?;
    let config = super::load_npm_config(&config_root);
    let policy = super::resolve_fetch_policy(&config_root);
    let client = RegistryClient::from_config_with_policy(config.clone(), policy);
    let tarball_path = source.clone();
    let (archive, manifest) =
        tokio::task::spawn_blocking(move || read_publish_tarball(&tarball_path))
            .await
            .into_diagnostic()
            .wrap_err_with(|| format!("publish tarball task failed for {}", source.display()))??;
    let tag = default_tag(&config_root);
    let outcome =
        publish_tarball(archive, manifest, &source, &config, &tag, &client, &args).await?;
    emit_outcome(&outcome, args.json)?;
    Ok(())
}

/// Whose configuration a folder is published with: the project's that the command
/// runs in, as npm and pnpm 11 do, so that a build output goes to the registry its
/// project names. One with an `.npmrc` of its own, or outside the project, has its own.
fn config_root(folder: &Path) -> miette::Result<PathBuf> {
    let project = crate::dirs::project_root_or_cwd()?;
    let real = |dir: &Path| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let own = folder.join(".npmrc").is_file() || !real(folder).starts_with(real(&project));
    Ok(if own { folder.to_path_buf() } else { project })
}

/// pnpm-compatible git pre-flight: in a git worktree, refuse to
/// publish when there are uncommitted tracked changes or when the
/// current branch isn't one of the conventional release branches.
/// Outside a git repo — or when `git` isn't on `PATH` — this is a
/// no-op (pnpm does the same; you just can't gate something you
/// can't observe).
fn enforce_git_checks(cwd: &Path) -> miette::Result<()> {
    // `git rev-parse --is-inside-work-tree` → "true" inside a repo,
    // error otherwise. We treat any failure as "not a git repo" and
    // skip the rest of the checks.
    let inside = std::process::Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(cwd)
        .output();
    let Ok(out) = inside else {
        return Ok(());
    };
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != "true" {
        return Ok(());
    }

    // `git status --porcelain` on tracked files only; `--untracked-files=no`
    // matches pnpm's logic (untracked files are fine — they just haven't
    // been added yet and won't be published).
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .current_dir(cwd)
        .output()
        .map_err(|e| miette!("failed to run `git status`: {e}"))?;
    if !status.status.success() {
        return Err(miette!(
            "git status failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    let dirty = String::from_utf8_lossy(&status.stdout);
    if !dirty.trim().is_empty() {
        return Err(miette!(
            "{}: working tree has uncommitted changes:\n{}\n\
             help: commit or stash them, or pass --no-git-checks to override",
            aube_util::cmd("publish"),
            dirty.trim_end()
        ));
    }

    // pnpm also refuses to publish off non-release branches (anything
    // other than `master`, `main`, or a semver `v*` branch). We match
    // that set exactly so `--no-git-checks` remains the only escape.
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .map_err(|e| miette!("failed to run `git rev-parse`: {e}"))?;
    if !branch.status.success() {
        return Ok(());
    }
    let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
    // Release-branch allowlist. `v1.x` / `release/1.2` pass; unrelated
    // prefixes like `vendor/` or `validation` do not. Match the pnpm
    // default (`master`, `main`) plus the semver-style variants aube
    // has historically accepted, but require the `v`/`release` prefix
    // to actually lead into a version segment.
    //
    // Detached HEAD (`git rev-parse --abbrev-ref HEAD` returns the
    // literal string `"HEAD"`) is intentionally allowed: tag-based CI
    // checkouts run in detached HEAD state, and that's the most common
    // automated publish flow. Users who want to refuse detached-HEAD
    // publishes can still require a specific branch via their own
    // git hook or CI gate — aube mirrors pnpm's default here.
    let is_version_branch = |b: &str, prefix: &str| -> bool {
        let Some(rest) = b.strip_prefix(prefix) else {
            return false;
        };
        rest.chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '/' || c == '-' || c == '.')
    };
    let ok = matches!(branch.as_str(), "master" | "main" | "HEAD")
        || is_version_branch(&branch, "v")
        || is_version_branch(&branch, "release");
    if !ok {
        return Err(miette!(
            "{}: current branch `{branch}` is not a release branch\n\
             help: switch to main/master or pass --no-git-checks to override",
            aube_util::cmd("publish")
        ));
    }
    Ok(())
}

/// Workspace fanout: discover packages, filter, and publish each one.
/// Exits non-zero if any per-package publish fails, but keeps going so
/// one bad package doesn't hide the state of the rest.
async fn run_recursive(
    source_root: &Path,
    args: &PublishArgs,
    filter: &aube_workspace::selector::EffectiveFilter,
) -> miette::Result<()> {
    let workspace_pkgs = aube_workspace::find_workspace_packages(source_root)
        .map_err(|e| miette!("failed to discover workspace packages: {e}"))?;
    if workspace_pkgs.is_empty() {
        return Err(miette!(
            "{}: no workspace packages found. \
             `--recursive` / `--filter` requires a workspace root (aube-workspace.yaml, pnpm-workspace.yaml, or package.json with a `workspaces` field) at {}",
            aube_util::cmd("publish"),
            source_root.display()
        ));
    }

    let selection = super::select_workspace(source_root, &workspace_pkgs, filter, "publish")?;
    if selection.selected().is_empty() && !filter.is_empty() {
        return super::no_projects_matched(source_root, filter, super::NoMatchReport::Quiet);
    }
    // Dependencies first, so the registry never offers a package whose own
    // sibling is not there yet.
    let selected = publishable(selection.into_ordered(), filter);
    if selected.is_empty() {
        if !filter.is_empty() {
            return Err(miette!(
                "{}: --filter {:?} did not match any workspace package",
                aube_util::cmd("publish"),
                filter
            ));
        }
        return Err(miette!(
            "{}: no publishable workspace packages (all private or empty)",
            aube_util::cmd("publish")
        ));
    }

    // Load `.npmrc` once from the workspace root, not from each package
    // subdir. pnpm walks both, but in practice auth tokens and scoped
    // registry overrides live in the root `.npmrc` (or ~/.npmrc) — a
    // per-package load would silently miss them and every package in
    // the fanout would 401/403 on read or "no auth token" on write.
    let config = super::load_npm_config(source_root);
    let tag = default_tag(source_root);
    let policy = super::resolve_fetch_policy(source_root);
    let client = RegistryClient::from_config_with_policy(config.clone(), policy);

    let mut outcomes: Vec<PublishOutcome> = Vec::new();
    let mut failures: Vec<(String, miette::Report)> = Vec::new();
    for pkg_dir in &selected {
        // Each package carries its own display label for error attribution
        // — workspace folder names are usually more stable than package
        // names under refactors, so we lean on the path.
        match publish_one(pkg_dir, &config, &tag, &client, args, true).await {
            Ok(outcome) => outcomes.push(outcome),
            Err(e) => failures.push((pkg_dir.display().to_string(), e)),
        }
    }

    if args.json {
        emit_json_outcomes(&outcomes)?;
    } else {
        for o in &outcomes {
            emit_outcome_line(o);
        }
    }

    if !failures.is_empty() {
        let joined = failures
            .iter()
            .map(|(p, e)| format!("  {p}: {e}"))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(miette!(
            "{}: {} failed:\n{joined}",
            aube_util::cmd("publish"),
            pluralizer::pluralize("package", failures.len() as isize, true)
        ));
    }
    Ok(())
}

/// Narrow a discovered workspace-package list to the ones we should
/// try to publish. Drops packages without a `name`/`version`, drops
/// private packages, and (if `filters` is non-empty) keeps only those
/// matching at least one selector.
#[cfg(test)]
fn select_workspace_packages(
    workspace_root: &Path,
    workspace_pkgs: &[PathBuf],
    filters: &aube_workspace::selector::EffectiveFilter,
) -> miette::Result<Vec<PathBuf>> {
    let selected = super::select_projects(workspace_root, workspace_pkgs, filters, "publish")?;
    Ok(publishable(selected, filters))
}

fn publishable(
    selected: Vec<aube_workspace::selector::SelectedPackage>,
    filters: &aube_workspace::selector::EffectiveFilter,
) -> Vec<PathBuf> {
    let seen_names: Vec<String> = selected.iter().filter_map(|p| p.name.clone()).collect();
    let out: Vec<PathBuf> = selected
        .into_iter()
        .filter(|p| p.name.is_some() && p.version.is_some() && !p.private)
        .map(|p| p.dir)
        .collect();
    if !filters.is_empty() && out.is_empty() && !seen_names.is_empty() {
        tracing::debug!("aube publish: known workspace packages: {seen_names:?}");
    }
    out
}

/// Result of a single-package publish attempt. Carries the resolved
/// name/version unconditionally so the `AlreadyPublished` skip path
/// can report without having built a tarball. The `archive` is only
/// present for outcomes that actually built one (published + dry-run);
/// skipping a package that's already on the registry deliberately
/// avoids the expensive `build_archive` / body-hash work, which is
/// the whole point of the pre-PUT existence check.
struct PublishOutcome {
    name: String,
    version: String,
    registry_url: String,
    archive: Option<BuiltArchive>,
    status: PublishStatus,
}

#[derive(Debug, PartialEq, Eq)]
struct PublishTarget {
    name: String,
    version: String,
    registry_url: String,
    /// [`PublishRegistry::scope_set_in`](crate::commands::exportable_manifest::PublishRegistry).
    scope_set_in: Option<&'static str>,
    tag: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishStatus {
    Published,
    DryRun,
    AlreadyPublished,
}

/// Publish a single package rooted at `pkg_dir`. All registry work
/// lives here so `run` and `run_recursive` share one code path. `config`
/// and `default_tag` are loaded once at the workspace root by the caller so
/// every package in a fanout sees the same settings.
async fn publish_one(
    pkg_dir: &Path,
    config: &NpmConfig,
    default_tag: &str,
    client: &RegistryClient,
    args: &PublishArgs,
    fanout: bool,
) -> miette::Result<PublishOutcome> {
    // Resolve the initial target before lifecycle hooks so an
    // already-published package in a recursive fanout keeps its
    // script-free, archive-free fast path, matching pnpm. A direct
    // publish must still run hooks before deciding which final target
    // is already published because a hook can rewrite that identity.
    let manifest = PackageJson::from_path(&pkg_dir.join("package.json"))
        .map_err(miette::Report::new)
        .wrap_err_with(|| format!("failed to read {}/package.json", pkg_dir.display()))?;
    let initial_target = resolve_publish_target(&manifest, pkg_dir, config, default_tag, args)?;
    // The folder that is packed can have a `package.json` that names another
    // registry, which this version may not be on. That one is asked after the hooks.
    let goes_elsewhere = super::pack::published_manifest(pkg_dir)
        .and_then(|packed| resolve_publish_target(&packed, pkg_dir, config, default_tag, args))
        .is_ok_and(|packed| {
            packed.name != initial_target.name || packed.registry_url != initial_target.registry_url
        });
    let is_on_registry = async |target: &PublishTarget| {
        version_on_registry(client, &target.registry_url, &target.name, &target.version).await
    };
    let initial_already_published = if args.dry_run || args.force || goes_elsewhere {
        None
    } else {
        Some(is_on_registry(&initial_target).await)
    };
    if initial_already_published == Some(true) && fanout {
        return Ok(PublishOutcome {
            name: initial_target.name,
            version: initial_target.version,
            registry_url: initial_target.registry_url,
            archive: None,
            status: PublishStatus::AlreadyPublished,
        });
    }

    // Hooks may rewrite name, version, registry, or tag. Re-resolve the
    // complete target afterward and recheck the registry if it changed.
    let scripts = LifecycleScripts::for_cwd(pkg_dir, args.ignore_scripts);
    run_publish_lifecycle_pre(scripts, pkg_dir, &manifest).await?;
    let project = super::pack::read_root_manifest(pkg_dir)?;
    let packed_dir = super::pack::packed_dir(pkg_dir)?;
    let manifest = super::pack::published_manifest(pkg_dir)?;
    let target = resolve_publish_target(&manifest, &packed_dir, config, default_tag, args)?;

    // Pre-flight: ask the registry whether `name@version` is already
    // there. In fanout mode a hit is a silent skip (so `-r publish` is
    // idempotent on partial success) and in single-package mode it is
    // a hard error with a clear message — pnpm's behavior. `--force`
    // opts out of both: it turns the skip into a PUT and suppresses
    // the single-package error, leaving the registry to decide whether
    // a republish is allowed (npm refuses, Verdaccio usually accepts).
    let already_published = match initial_already_published {
        _ if args.dry_run || args.force => false,
        Some(known) if target == initial_target => known,
        _ => is_on_registry(&target).await,
    };
    if already_published {
        if fanout {
            return Ok(PublishOutcome {
                name: target.name,
                version: target.version,
                registry_url: target.registry_url,
                archive: None,
                status: PublishStatus::AlreadyPublished,
            });
        }
        return Err(already_published_error(&target));
    }

    // The tarball build only happens now that we know we're actually
    // going to PUT. A recursive no-op publish still avoids file
    // collection, gzip, and body hashing.
    let (archive, manifest) = build_archive_for_publish(&packed_dir)?;
    super::pack::run_pack_lifecycle_post(scripts, pkg_dir).await?;

    let lifecycle = Some((scripts, pkg_dir, &project));
    publish_archive(archive, manifest, target, client, args, lifecycle).await
}

async fn publish_tarball(
    archive: BuiltArchive,
    manifest: PackageJson,
    tarball_path: &Path,
    config: &NpmConfig,
    default_tag: &str,
    client: &RegistryClient,
    args: &PublishArgs,
) -> miette::Result<PublishOutcome> {
    let target = resolve_publish_target(&manifest, tarball_path, config, default_tag, args)?;
    if !args.dry_run
        && !args.force
        && version_on_registry(client, &target.registry_url, &target.name, &target.version).await
    {
        return Err(already_published_error(&target));
    }

    publish_archive(archive, manifest, target, client, args, None).await
}

async fn publish_archive(
    archive: BuiltArchive,
    manifest: PackageJson,
    target: PublishTarget,
    client: &RegistryClient,
    args: &PublishArgs,
    lifecycle: Option<(LifecycleScripts, &Path, &PackageJson)>,
) -> miette::Result<PublishOutcome> {
    ensure_registry_address(&target.registry_url)?;
    if let Some(typed) = args.network.registry.as_deref()
        && let Some(place) = target.scope_set_in
        && let Some((scope, _)) = target.name.split_once('/')
        && normalize_registry_url_pub(typed) != target.registry_url
    {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_PUBLISH_REGISTRY_OVERRULED,
            "{}: publishing to {} and not to `--registry`, because `{scope}:registry` is set in {place}",
            target.name,
            aube_util::url::redact_url(&target.registry_url),
        );
    }
    if args.dry_run {
        // Verify ambient OIDC availability without contacting Fulcio/Rekor,
        // keeping dry-run side-effect free while still validating CI setup.
        if args.provenance {
            crate::commands::publish_provenance::probe_oidc_available()
                .await
                .wrap_err("--dry-run --provenance: OIDC probe failed")?;
        }
        return Ok(PublishOutcome {
            name: archive.name.clone(),
            version: archive.version.clone(),
            registry_url: target.registry_url,
            archive: Some(archive),
            status: PublishStatus::DryRun,
        });
    }

    // Sigstore signing is the one step here that can take seconds
    // (Fulcio + Rekor + optional TSA round-trips), so we do it *before*
    // serializing the publish body rather than after — a signing
    // failure should never leave us with a half-built request.
    let provenance_bundle = if args.provenance {
        Some(
            crate::commands::publish_provenance::generate(
                &archive.tarball,
                &archive.name,
                &archive.version,
            )
            .await
            .wrap_err("failed to generate SLSA provenance attestation")?,
        )
    } else {
        None
    };

    // Same publishConfig precedence story for `access`. CLI flag
    // wins, then manifest.publishConfig.access, then default.
    // Without this, a first-time `@scope/pkg` publish with
    // `publishConfig.access=public` in package.json would fail with
    // 402 unless the user also passed `--access public` on every
    // publish invocation. Re-derive from the post-hook manifest so
    // `prepublishOnly`-injected publishConfig entries are honored.
    let pc_access = manifest
        .extra
        .get("publishConfig")
        .and_then(|v| v.as_object())
        .and_then(|p| p.get("access"))
        .and_then(|v| v.as_str());
    let effective_access = args.access.as_deref().or(pc_access);

    let body = build_publish_body(
        &archive,
        &manifest,
        &target.registry_url,
        &target.tag,
        effective_access,
        provenance_bundle.as_deref(),
    )?;

    let url = put_url(&target.registry_url, &target.name);
    let trusted_publish_token =
        trusted_publish_token(client, &target.registry_url, &target.name).await?;
    if trusted_publish_token.is_none() {
        ensure_registry_auth_for_package(client, &target.registry_url, &target.name)?;
    }
    let body_bytes = serde_json::to_vec(&body).into_diagnostic()?;
    match send_publish_put(
        client,
        &url,
        &target.registry_url,
        &archive.name,
        body_bytes.clone(),
        trusted_publish_token.as_deref(),
        args.otp.as_deref(),
    )
    .await?
    {
        Ok(()) => {}
        Err(first) if args.otp.is_none() && publish_failure_needs_otp(&first) => {
            let otp = read_publish_otp(&archive.name, &archive.version)?;
            if let Err(second) = send_publish_put(
                client,
                &url,
                &target.registry_url,
                &archive.name,
                body_bytes,
                trusted_publish_token.as_deref(),
                Some(&otp),
            )
            .await?
            {
                return Err(publish_failure_report(second));
            }
        }
        Err(failure) => return Err(publish_failure_report(failure)),
    }

    if let Some((scripts, pkg_dir, project)) = lifecycle {
        run_publish_lifecycle_post(scripts, pkg_dir, project).await?;
    }

    Ok(PublishOutcome {
        name: archive.name.clone(),
        version: archive.version.clone(),
        registry_url: target.registry_url,
        archive: Some(archive),
        status: PublishStatus::Published,
    })
}

fn normalize_archive_for_publish(archive: &mut BuiltArchive) {
    let version = normalize_publish_version(&archive.version);
    archive.version = version;
    archive.filename = tarball_filename(&archive.name, &archive.version);
}

/// The `tag` setting, `latest` unless the project or the user has one.
fn default_tag(root: &Path) -> String {
    super::with_settings_ctx(root, aube_settings::resolved::tag)
}

fn resolve_publish_target(
    manifest: &PackageJson,
    pkg_dir: &Path,
    config: &NpmConfig,
    default_tag: &str,
    args: &PublishArgs,
) -> miette::Result<PublishTarget> {
    let name = published_name(manifest)
        .wrap_err_with(|| format!("publish: invalid {}/package.json", pkg_dir.display()))?;
    let version = normalize_publish_version(manifest.version.as_deref().ok_or_else(|| {
        miette!(
            "publish: {}/package.json has no `version`",
            pkg_dir.display()
        )
    })?);

    // publishConfig overrides the published name and, when the user has not
    // passed `--tag`, the tag. The manifest name stays the workspace identity;
    // only registry-facing operations use the published target.
    let registry = publish_registry(
        Some(manifest),
        &name,
        args.network.registry.as_deref(),
        config,
    );
    let publish_config = manifest
        .extra
        .get("publishConfig")
        .and_then(|value| value.as_object());
    let tag = args
        .tag
        .as_deref()
        .or_else(|| {
            publish_config
                .and_then(|config| config.get("tag"))
                .and_then(|value| value.as_str())
        })
        .unwrap_or(default_tag)
        .to_string();

    Ok(PublishTarget {
        name,
        version,
        registry_url: registry.url,
        scope_set_in: registry.scope_set_in,
        tag,
    })
}

fn already_published_error(target: &PublishTarget) -> miette::Report {
    miette!(
        "{}: {}@{} is already on {}\n\
         help: pass --force to republish (the registry must allow it; npm's public registry does not)",
        aube_util::cmd("publish"),
        target.name,
        target.version,
        aube_util::url::redact_url(&target.registry_url),
    )
}

const MAX_PUBLISH_TARBALL_DECOMPRESSED_BYTES: u64 = 1 << 30;
const MAX_PUBLISH_TARBALL_ENTRIES: usize = 200_000;
const MAX_PUBLISH_PACKAGE_JSON_BYTES: u64 = 8 << 20;

fn invalid_publish_tarball(path: &Path, reason: impl std::fmt::Display) -> miette::Report {
    miette!(
        code = aube_codes::errors::ERR_AUBE_TARBALL_EXTRACT,
        "invalid publish tarball {}: {reason}",
        path.display()
    )
}

/// Load a prebuilt npm tarball without rewriting it. Only metadata needed for
/// the registry document and publish report is decoded; the original gzip
/// bytes remain the attachment that gets hashed, signed, and uploaded.
fn read_publish_tarball(path: &Path) -> miette::Result<(BuiltArchive, PackageJson)> {
    let tarball = std::fs::read(path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read publish tarball {}", path.display()))?;
    if !tarball.starts_with(&[0x1f, 0x8b]) {
        return Err(invalid_publish_tarball(
            path,
            "input is not gzip-compressed",
        ));
    }
    let gz = flate2::read::GzDecoder::new(tarball.as_slice());
    let capped = gz.take(MAX_PUBLISH_TARBALL_DECOMPRESSED_BYTES);
    let mut archive = tar::Archive::new(capped);
    let entries = archive
        .entries()
        .map_err(|e| invalid_publish_tarball(path, e))?;

    let mut files = Vec::new();
    let mut unpacked_size = 0_u64;
    let mut manifest_bytes = None;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_PUBLISH_TARBALL_ENTRIES {
            return Err(invalid_publish_tarball(
                path,
                format_args!("archive exceeds {MAX_PUBLISH_TARBALL_ENTRIES} entries"),
            ));
        }
        let mut entry = entry.map_err(|e| invalid_publish_tarball(path, e))?;
        let entry_path = entry
            .path()
            .map_err(|e| invalid_publish_tarball(path, e))?
            .into_owned();
        let is_file = entry.header().entry_type().is_file();
        if is_file {
            unpacked_size = unpacked_size
                .checked_add(entry.size())
                .ok_or_else(|| invalid_publish_tarball(path, "unpacked size overflow"))?;
            let relative = entry_path.components().skip(1).collect::<PathBuf>();
            if !relative.as_os_str().is_empty() {
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }

        let is_manifest = is_file
            && entry_path.components().count() == 2
            && entry_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "package.json");
        if is_manifest && manifest_bytes.is_none() {
            let mut bytes = Vec::new();
            entry
                .by_ref()
                .take(MAX_PUBLISH_PACKAGE_JSON_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| invalid_publish_tarball(path, e))?;
            if bytes.len() as u64 > MAX_PUBLISH_PACKAGE_JSON_BYTES {
                return Err(invalid_publish_tarball(path, "package.json exceeds 8 MiB"));
            }
            manifest_bytes = Some(bytes);
        }
    }

    let manifest_bytes = manifest_bytes
        .ok_or_else(|| invalid_publish_tarball(path, "archive has no top-level package.json"))?;
    let manifest = PackageJson::from_slice(&manifest_bytes)
        .map_err(|e| invalid_publish_tarball(path, format_args!("invalid package.json: {e}")))?;
    let name = published_name(&manifest).map_err(|e| invalid_publish_tarball(path, e))?;
    let version = normalize_publish_version(
        manifest
            .version
            .as_deref()
            .ok_or_else(|| invalid_publish_tarball(path, "package.json has no `version`"))?,
    );

    Ok((
        BuiltArchive {
            filename: tarball_filename(&name, &version),
            name,
            version,
            files,
            unpacked_size,
            tarball,
        },
        manifest,
    ))
}

fn build_archive_for_publish(pkg_dir: &Path) -> miette::Result<(BuiltArchive, PackageJson)> {
    let manifest_path = pkg_dir.join("package.json");
    let raw = aube_util::package_json::read(&manifest_path)
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to read {}", manifest_path.display()))?;
    let manifest = PackageJson::from_slice(raw.as_bytes())
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to parse {}", manifest_path.display()))?;
    let name = published_name(&manifest)
        .wrap_err_with(|| format!("publish: invalid {}", manifest_path.display()))?;
    let mut manifest_json: serde_json::Value =
        aube_util::package_json::parse(&raw).into_diagnostic()?;
    super::exportable_manifest::export_manifest(pkg_dir, &mut manifest_json)?;
    if let Some(obj) = manifest_json.as_object_mut() {
        obj.insert("name".into(), name.clone().into());
    }
    let Some(raw_version) = manifest_json.get("version").and_then(|v| v.as_str()) else {
        let rewritten_manifest = serde_json::from_value(manifest_json.clone()).into_diagnostic()?;
        let mut archive = build_archive_with_package_json(
            pkg_dir,
            Some(serde_json::to_vec_pretty(&manifest_json).into_diagnostic()?),
            Purpose::Publish,
        )?;
        archive.name = name;
        archive.filename = tarball_filename(&archive.name, &archive.version);
        return Ok((archive, rewritten_manifest));
    };
    let version = normalize_publish_version(raw_version);
    if let Some(obj) = manifest_json.as_object_mut() {
        obj.insert("version".into(), version.into());
    }
    let rewritten_manifest = serde_json::from_value(manifest_json.clone()).into_diagnostic()?;
    let mut package_json = serde_json::to_vec_pretty(&manifest_json).into_diagnostic()?;
    package_json.push(b'\n');

    let mut archive =
        build_archive_with_package_json(pkg_dir, Some(package_json), Purpose::Publish)?;
    archive.name = name;
    normalize_archive_for_publish(&mut archive);
    Ok((archive, rewritten_manifest))
}

fn normalize_publish_version(version: &str) -> String {
    node_semver::Version::parse(version)
        .map(|v| v.to_string())
        .unwrap_or_else(|_| version.to_string())
}

#[derive(Debug, Deserialize)]
struct GitHubOidcResponse {
    value: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NpmOidcExchangeResponse {
    token: Option<String>,
}

/// Try npm Trusted Publishing before falling back to traditional `.npmrc`
/// auth. npm's OIDC exchange is publish-specific: the CI-issued ID token must
/// have audience `npm:<registry-host>`, then the registry returns a short-lived
/// package-scoped token used as the PUT bearer token.
async fn trusted_publish_token(
    client: &RegistryClient,
    registry_url: &str,
    package_name: &str,
) -> miette::Result<Option<String>> {
    let Some(id_token) = npm_oidc_id_token(client, registry_url).await? else {
        return Ok(None);
    };
    exchange_npm_oidc_token(client, registry_url, package_name, &id_token).await
}

async fn npm_oidc_id_token(
    client: &RegistryClient,
    registry_url: &str,
) -> miette::Result<Option<String>> {
    if let Ok(token) = std::env::var("NPM_ID_TOKEN")
        && !token.trim().is_empty()
    {
        return Ok(Some(token));
    }

    if std::env::var("GITHUB_ACTIONS").is_err() {
        return Ok(None);
    }
    let Ok(request_url) = std::env::var("ACTIONS_ID_TOKEN_REQUEST_URL") else {
        return Ok(None);
    };
    let Ok(request_token) = std::env::var("ACTIONS_ID_TOKEN_REQUEST_TOKEN") else {
        return Ok(None);
    };
    if request_url.trim().is_empty() || request_token.trim().is_empty() {
        return Ok(None);
    }

    let registry = Url::parse(registry_url)
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "invalid registry URL for npm OIDC: {}",
                aube_util::url::redact_url(registry_url)
            )
        })?;
    let host = registry
        .host_str()
        .ok_or_else(|| miette!("invalid registry URL for npm OIDC: missing host"))?;
    let audience = format!("npm:{host}");

    let mut url = Url::parse(&request_url)
        .into_diagnostic()
        .wrap_err("invalid ACTIONS_ID_TOKEN_REQUEST_URL")?;
    url.query_pairs_mut().append_pair("audience", &audience);

    let resp = match client
        .request(reqwest::Method::GET, url.as_str(), registry_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(request_token)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            tracing::debug!(
                error = %e,
                "GitHub Actions OIDC token request failed; falling back to configured registry auth"
            );
            return Ok(None);
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        tracing::debug!(
            %status,
            body = body.trim(),
            "GitHub Actions OIDC token request failed; falling back to configured registry auth"
        );
        return Ok(None);
    }
    let Ok(body) = resp.json::<GitHubOidcResponse>().await else {
        tracing::debug!(
            "failed to parse GitHub Actions OIDC token response; falling back to configured registry auth"
        );
        return Ok(None);
    };
    Ok(body.value.filter(|token| !token.trim().is_empty()))
}

async fn exchange_npm_oidc_token(
    client: &RegistryClient,
    registry_url: &str,
    package_name: &str,
    id_token: &str,
) -> miette::Result<Option<String>> {
    let endpoint = format!(
        "{}/-/npm/v1/oidc/token/exchange/package/{}",
        registry_url.trim_end_matches('/'),
        encode_package_name(package_name)
    );
    let resp = client
        .request(reqwest::Method::POST, &endpoint, registry_url)
        .bearer_auth(id_token)
        .send()
        .await
        .into_diagnostic()
        .wrap_err_with(|| {
            format!(
                "failed to exchange npm OIDC token at {}",
                aube_util::url::redact_url(&endpoint)
            )
        })?;
    if !resp.status().is_success() {
        tracing::debug!(
            status = %resp.status(),
            "npm OIDC token exchange failed; falling back to configured registry auth"
        );
        return Ok(None);
    }
    let body = resp
        .json::<NpmOidcExchangeResponse>()
        .await
        .into_diagnostic()
        .wrap_err("failed to parse npm OIDC token exchange response")?;
    Ok(body.token.filter(|token| !token.trim().is_empty()))
}

struct PublishHttpFailure {
    status: reqwest::StatusCode,
    body: String,
}

async fn send_publish_put(
    client: &RegistryClient,
    url: &str,
    registry_url: &str,
    name: &str,
    body: Vec<u8>,
    trusted_publish_token: Option<&str>,
    otp: Option<&str>,
) -> miette::Result<Result<(), PublishHttpFailure>> {
    let mut req = if let Some(token) = trusted_publish_token {
        client
            .request(reqwest::Method::PUT, url, registry_url)
            .bearer_auth(token)
    } else {
        client.authed_request_for_package(reqwest::Method::PUT, url, registry_url, name)
    }
    .header("content-type", "application/json")
    .body(body);
    if let Some(otp) = otp {
        req = req.header("npm-otp", otp);
    }

    let resp = client
        .send_retried(req)
        .await
        .into_diagnostic()
        .wrap_err_with(|| format!("failed to PUT {}", aube_util::url::redact_url(url)))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Ok(Err(PublishHttpFailure { status, body }));
    }

    Ok(Ok(()))
}

fn publish_failure_report(failure: PublishHttpFailure) -> miette::Report {
    miette!(
        "publish failed: {}: {}",
        failure.status,
        failure.body.trim()
    )
}

fn publish_failure_needs_otp(failure: &PublishHttpFailure) -> bool {
    if failure.status != reqwest::StatusCode::UNAUTHORIZED
        && failure.status != reqwest::StatusCode::FORBIDDEN
    {
        return false;
    }
    let body = failure.body.to_ascii_lowercase();
    let requires = body.contains("required") || body.contains("requires");
    let two_factor =
        body.contains("two-factor") || body.contains("two factor") || body.contains("2fa");
    body.contains("eotp")
        || body.contains("npm-otp")
        || body.contains("one-time password")
        || body.contains("one-time pass")
        || body.contains("one time password")
        || body.contains("one time pass")
        || (body.contains("otp") && requires)
        || (two_factor && requires)
}

fn read_publish_otp(name: &str, version: &str) -> miette::Result<String> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(miette!(
            "publish requires a one-time password (OTP) for {name}@{version}\n\
             help: pass --otp <CODE> when running non-interactively"
        ));
    }

    let description = format!("Enter one-time password for {name}@{version}");
    let otp = demand::Input::new("OTP")
        .description(&description)
        .mask_on_submit(true)
        .run()
        .into_diagnostic()
        .wrap_err("failed to read OTP")?;
    let otp = otp.trim().to_string();
    if otp.is_empty() {
        return Err(miette!("no OTP entered"));
    }
    Ok(otp)
}

/// Pre-pack chain for publish: `prepublishOnly` → `prepublish` →
/// `prepack` → `prepare`. The initial "already on registry" fast path
/// returns before this chain. When hooks run they are followed by a
/// second preflight if they rewrote the publish identity. `prepublish` is
/// deprecated by npm but pnpm still runs it on publish, so we match
/// pnpm for the common case the discussion in #253 flagged. The
/// manifest is threaded through so the whole chain shares a single
/// parse of `package.json`.
async fn run_publish_lifecycle_pre(
    scripts: LifecycleScripts,
    pkg_dir: &Path,
    manifest: &PackageJson,
) -> miette::Result<()> {
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "prepublishOnly").await?;
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "prepublish").await?;
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "prepack").await?;
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "prepare").await?;
    Ok(())
}

/// Post-upload chain for publish: `publish` → `postpublish`. These
/// run only after a successful PUT — a non-2xx response short-circuits
/// out before we get here, matching pnpm.
async fn run_publish_lifecycle_post(
    scripts: LifecycleScripts,
    pkg_dir: &Path,
    manifest: &PackageJson,
) -> miette::Result<()> {
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "publish").await?;
    super::pack::run_root_lifecycle_script(scripts, pkg_dir, manifest, "postpublish").await?;
    Ok(())
}

/// GET `{registry}/{name}` and check whether `versions[version]` is
/// present. Any transport/parse failure returns `false` so we fall
/// through to the PUT and let the registry itself reject duplicates —
/// being *wrong* about "already published" is worse than a harmless
/// extra PUT attempt. The GET is sent through the same registry client
/// we'd use for the PUT so private registries (Verdaccio auth, GitHub
/// Packages, Artifactory) can actually answer it.
async fn version_on_registry(
    client: &RegistryClient,
    registry_url: &str,
    name: &str,
    version: &str,
) -> bool {
    let url = put_url(registry_url, name);
    let request = client.authed_request_for_package(reqwest::Method::GET, &url, registry_url, name);
    let Ok(resp) = client.send_retried(request).await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    let Ok(doc) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    doc.get("versions").and_then(|v| v.get(version)).is_some()
}

fn emit_outcome(outcome: &PublishOutcome, as_json: bool) -> miette::Result<()> {
    if as_json {
        emit_json_single(outcome)
    } else {
        emit_outcome_line(outcome);
        Ok(())
    }
}

fn emit_outcome_line(outcome: &PublishOutcome) {
    match outcome.status {
        PublishStatus::DryRun => {
            println!("{}", dry_run_outcome_line(outcome));
            if let Some(archive) = &outcome.archive {
                for f in &archive.files {
                    println!("  {f}");
                }
            }
        }
        PublishStatus::Published => {
            println!("+ {}@{}", outcome.name, outcome.version);
        }
        PublishStatus::AlreadyPublished => {
            println!(
                "= {}@{} (already on registry, skipping)",
                outcome.name, outcome.version
            );
        }
    }
}

fn dry_run_outcome_line(outcome: &PublishOutcome) -> String {
    format!(
        "+ {}@{} (dry run, would PUT to {})",
        outcome.name,
        outcome.version,
        aube_util::url::redact_url(&put_url(&outcome.registry_url, &outcome.name))
    )
}

fn emit_json_outcomes(outcomes: &[PublishOutcome]) -> miette::Result<()> {
    let out = serde_json::to_string_pretty(&publish_outcomes_json(outcomes)).into_diagnostic()?;
    println!("{out}");
    Ok(())
}

fn emit_json_single(outcome: &PublishOutcome) -> miette::Result<()> {
    let out = serde_json::to_string_pretty(&publish_outcome_json(outcome)).into_diagnostic()?;
    println!("{out}");
    Ok(())
}

fn publish_outcomes_json(outcomes: &[PublishOutcome]) -> serde_json::Value {
    match outcomes {
        [outcome] => publish_outcome_json(outcome),
        _ => publish_outcomes_json_array(outcomes),
    }
}

fn publish_outcomes_json_array(outcomes: &[PublishOutcome]) -> serde_json::Value {
    serde_json::Value::Array(outcomes.iter().map(publish_outcome_json).collect())
}

fn publish_outcome_json(outcome: &PublishOutcome) -> serde_json::Value {
    let status = match outcome.status {
        PublishStatus::Published => "published",
        PublishStatus::AlreadyPublished => "skipped",
        PublishStatus::DryRun => "dry-run",
    };
    let mut obj = serde_json::json!({
        "id": format!("{}@{}", outcome.name, outcome.version),
        "name": outcome.name,
        "version": outcome.version,
        "status": status,
    });
    if let Some(archive) = &outcome.archive {
        let (shasum, integrity) = archive_hashes(archive);
        let m = obj.as_object_mut().expect("json object");
        m.insert("size".into(), archive.tarball.len().into());
        m.insert("unpackedSize".into(), archive.unpacked_size.into());
        m.insert("shasum".into(), shasum.into());
        m.insert("integrity".into(), integrity.into());
        m.insert("filename".into(), archive.filename.clone().into());
        m.insert(
            "files".into(),
            serde_json::Value::Array(
                archive
                    .files
                    .iter()
                    .map(|p| serde_json::json!({"path": p}))
                    .collect(),
            ),
        );
        m.insert("entryCount".into(), archive.files.len().into());
        m.insert("bundled".into(), serde_json::Value::Array(Vec::new()));
    }
    obj
}

/// `{registry}/{name}`. Uses the shared `encode_package_name` helper
/// from `commands/mod.rs` so `publish` and `unpublish` can't drift on
/// URL shape.
fn put_url(registry: &str, name: &str) -> String {
    let base = registry.trim_end_matches('/');
    format!("{base}/{}", encode_package_name(name))
}

/// Assemble the JSON body npm/pnpm send for `PUT /<name>`. The tarball
/// URL we hand the registry is where *we think* the file will live; real
/// registries rewrite it on ingest, so its exact form only needs to be
/// parseable — we use `{registry}/{name}/-/{filename}` to match pnpm.
fn build_publish_body(
    archive: &BuiltArchive,
    manifest: &PackageJson,
    registry_url: &str,
    tag: &str,
    access: Option<&str>,
    provenance_bundle_json: Option<&str>,
) -> miette::Result<serde_json::Value> {
    let (shasum, integrity) = archive_hashes(archive);
    let b64_tarball = base64::engine::general_purpose::STANDARD.encode(&archive.tarball);

    // The registry keys the attachment and the tarball URI by the
    // scope-preserving `<name>-<version>.tgz` form — `@scope/pkg`
    // stays `@scope/pkg-1.2.3.tgz`, not the flattened `scope-pkg`
    // used for the on-disk pack filename. GitHub Packages rejects the
    // flattened key with `no attachments present in packument`.
    let attachment_name = publish_attachment_name(&archive.name, &archive.version);
    let tarball_url = format!(
        "{}/{}/-/{}",
        registry_url.trim_end_matches('/'),
        archive.name,
        attachment_name
    );

    // Start from the manifest JSON so every field the user set (scripts,
    // keywords, repository, ...) reaches the registry, then bolt on the
    // `_id` and `dist` block that the publish protocol requires.
    let mut version_doc = serde_json::to_value(manifest).into_diagnostic()?;
    normalize_publish_manifest(&mut version_doc);
    let obj = version_doc
        .as_object_mut()
        .ok_or_else(|| miette!("manifest did not serialize to a JSON object"))?;
    obj.insert("name".into(), archive.name.clone().into());
    obj.insert("version".into(), archive.version.clone().into());
    obj.insert(
        "_id".into(),
        format!("{}@{}", archive.name, archive.version).into(),
    );
    obj.insert(
        "dist".into(),
        serde_json::json!({
            "shasum": shasum,
            "integrity": integrity,
            "tarball": tarball_url,
        }),
    );

    let mut body = serde_json::json!({
        "_id": archive.name,
        "name": archive.name,
        "dist-tags": { tag: archive.version },
        "versions": { archive.version.clone(): version_doc },
        "_attachments": {
            attachment_name.clone(): {
                "content_type": "application/octet-stream",
                "data": b64_tarball,
                "length": archive.tarball.len(),
            }
        }
    });
    if let Some(access) = access {
        body.as_object_mut()
            .unwrap()
            .insert("access".into(), access.into());
    }

    // Provenance: npm's publish protocol expects the sigstore bundle to
    // ride along as an extra `_attachments` entry keyed by
    // `<name>-<version>.sigstore` with the DSSE bundle v0.3 media type.
    // The registry re-exposes it through the `/-/npm/v1/attestations/<pkg>`
    // endpoint, which is what lights up the "provenance" badge on npmjs.
    //
    // Unlike the tarball attachment, `data` here is the *raw* JSON
    // string, not base64 — that's what `libnpmpublish` sends and what
    // the registry parses. Sending base64 instead would leave `data`
    // and `length` out of sync (length is the raw byte count) and the
    // registry would fail to decode the bundle.
    if let Some(bundle_json) = provenance_bundle_json {
        let attachment_name = format!("{}-{}.sigstore", archive.name, archive.version);
        let length = bundle_json.len();
        body.as_object_mut()
            .unwrap()
            .get_mut("_attachments")
            .and_then(|v| v.as_object_mut())
            .ok_or_else(|| miette!("publish body missing _attachments object"))?
            .insert(
                attachment_name,
                serde_json::json!({
                    "content_type": "application/vnd.dev.sigstore.bundle+json;version=0.3",
                    "data": bundle_json,
                    "length": length,
                }),
            );
    }

    Ok(body)
}

fn normalize_publish_manifest(manifest: &mut serde_json::Value) {
    let Some(obj) = manifest.as_object_mut() else {
        return;
    };
    let Some(repository) = obj.get_mut("repository") else {
        return;
    };
    let Some(url) = repository.as_str().and_then(normalize_repository_url) else {
        return;
    };
    *repository = serde_json::json!({
        "type": "git",
        "url": url,
    });
}

fn normalize_repository_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.contains("://") || raw.starts_with("git@") {
        return Some(raw.to_string());
    }
    for (prefix, host) in [
        ("github:", "github.com"),
        ("gitlab:", "gitlab.com"),
        ("bitbucket:", "bitbucket.org"),
    ] {
        if let Some(path) = raw.strip_prefix(prefix) {
            return hosted_repository_url(host, path);
        }
    }
    if raw.split('/').count() == 2 && !raw.contains(':') {
        return hosted_repository_url("github.com", raw);
    }
    Some(raw.to_string())
}

fn hosted_repository_url(host: &str, path: &str) -> Option<String> {
    let path = path.trim_matches('/');
    if path.is_empty() {
        return None;
    }
    let (path, suffix) = path.split_once('#').unwrap_or((path, ""));
    let fragment = if suffix.is_empty() {
        String::new()
    } else {
        format!("#{suffix}")
    };
    let git_path = if path.ends_with(".git") {
        path.to_string()
    } else {
        format!("{path}.git")
    };
    Some(format!("https://{host}/{git_path}{fragment}"))
}

/// Registry-compatible tarball name for the publish packument, keeping
/// the scope intact: `@scope/pkg` -> `@scope/pkg-1.2.3.tgz`. This is
/// what npm's `libnpmpublish` uses for the `_attachments` key and the
/// `dist.tarball` URI, and what GitHub Packages requires. Deliberately
/// distinct from `pack::tarball_filename`, which flattens the scope for
/// the on-disk `.tgz` name (`scope-pkg-1.2.3.tgz`).
fn publish_attachment_name(name: &str, version: &str) -> String {
    format!("{name}-{version}.tgz")
}

fn archive_hashes(archive: &BuiltArchive) -> (String, String) {
    let shasum = hex::encode(sha1::Sha1::digest(&archive.tarball));
    let digest = Sha512::digest(&archive.tarball);
    let integrity = format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(digest)
    );
    (shasum, integrity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_registry::config::registry_uri_key_pub;

    fn write_test_tarball(path: &Path, entries: &[(&str, &[u8])]) {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (entry_path, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, entry_path, *contents)
                .unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        std::fs::write(path, encoder.finish().unwrap()).unwrap();
    }

    #[test]
    fn put_url_encodes_scoped_slash() {
        assert_eq!(
            put_url("https://registry.npmjs.org/", "@scope/pkg"),
            "https://registry.npmjs.org/@scope%2Fpkg"
        );
    }

    #[test]
    fn put_url_plain_name() {
        assert_eq!(
            put_url("https://registry.npmjs.org", "lodash"),
            "https://registry.npmjs.org/lodash"
        );
    }

    #[test]
    fn publish_failure_detects_npm_otp_challenge() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::UNAUTHORIZED,
            body: r#"{"error":"EOTP","reason":"This operation requires a one-time password."}"#
                .into(),
        };
        assert!(publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_detects_npm_one_time_pass_challenge() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::UNAUTHORIZED,
            body: r#"{"error":"You must provide a one-time pass. Upgrade your client to npm@latest in order to use 2FA."}"#
                .into(),
        };
        assert!(publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_detects_npm_otp_header_hint() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::FORBIDDEN,
            body: "missing npm-otp header".into(),
        };
        assert!(publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_detects_two_factor_required_challenge() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::FORBIDDEN,
            body: "Package requires two-factor authentication for publishing".into(),
        };
        assert!(publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_detects_2fa_required_challenge() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::FORBIDDEN,
            body: "2FA is required for this operation".into(),
        };
        assert!(publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_does_not_prompt_for_plain_auth_failure() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::UNAUTHORIZED,
            body: "invalid npm token".into(),
        };
        assert!(!publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_does_not_prompt_for_unrelated_two_factor_text() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::FORBIDDEN,
            body: "two-factor authentication is disabled for this account".into(),
        };
        assert!(!publish_failure_needs_otp(&failure));
    }

    #[test]
    fn publish_failure_does_not_prompt_for_server_error() {
        let failure = PublishHttpFailure {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            body: "EOTP".into(),
        };
        assert!(!publish_failure_needs_otp(&failure));
    }

    fn write_manifest(dir: &Path, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("package.json");
        std::fs::write(&p, body).unwrap();
        dir.to_path_buf()
    }

    #[test]
    fn select_skips_private_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let a = write_manifest(&tmp.path().join("a"), r#"{"name":"a","version":"1.0.0"}"#);
        let b = write_manifest(
            &tmp.path().join("b"),
            r#"{"name":"b","version":"1.0.0","private":true}"#,
        );
        let out = select_workspace_packages(
            tmp.path(),
            &[a.clone(), b],
            &aube_workspace::selector::EffectiveFilter::default(),
        )
        .unwrap();
        assert_eq!(out, vec![a]);
    }

    #[test]
    fn select_respects_filter_exact_name() {
        let tmp = tempfile::tempdir().unwrap();
        let a = write_manifest(
            &tmp.path().join("a"),
            r#"{"name":"@scope/a","version":"1.0.0"}"#,
        );
        let b = write_manifest(&tmp.path().join("b"), r#"{"name":"b","version":"1.0.0"}"#);
        let out = select_workspace_packages(
            tmp.path(),
            &[a, b.clone()],
            &aube_workspace::selector::EffectiveFilter::from_filters(["b"]),
        )
        .unwrap();
        assert_eq!(out, vec![b]);
    }

    #[test]
    fn select_respects_filter_glob() {
        let tmp = tempfile::tempdir().unwrap();
        let a = write_manifest(
            &tmp.path().join("a"),
            r#"{"name":"@scope/a","version":"1.0.0"}"#,
        );
        let b = write_manifest(
            &tmp.path().join("b"),
            r#"{"name":"@scope/b","version":"1.0.0"}"#,
        );
        let c = write_manifest(
            &tmp.path().join("c"),
            r#"{"name":"other","version":"1.0.0"}"#,
        );
        let out = select_workspace_packages(
            tmp.path(),
            &[a.clone(), b.clone(), c],
            &aube_workspace::selector::EffectiveFilter::from_filters(["@scope/*"]),
        )
        .unwrap();
        assert_eq!(out, vec![a, b]);
    }

    #[test]
    fn select_skips_manifest_without_version() {
        let tmp = tempfile::tempdir().unwrap();
        let a = write_manifest(&tmp.path().join("a"), r#"{"name":"a"}"#);
        assert!(
            select_workspace_packages(
                tmp.path(),
                &[a],
                &aube_workspace::selector::EffectiveFilter::default(),
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn publish_json_single_uses_npm_compatible_object_shape() {
        let archive = BuiltArchive {
            name: "demo".to_string(),
            version: "1.2.3".to_string(),
            filename: "demo-1.2.3.tgz".to_string(),
            files: vec!["package.json".to_string(), "index.js".to_string()],
            unpacked_size: 42,
            tarball: b"archive bytes".to_vec(),
        };
        let outcome = PublishOutcome {
            name: "demo".to_string(),
            version: "1.2.3".to_string(),
            registry_url: "https://registry.npmjs.org/".to_string(),
            archive: Some(archive),
            status: PublishStatus::Published,
        };
        let json = publish_outcome_json(&outcome);
        assert_eq!(json.get("id").and_then(|v| v.as_str()), Some("demo@1.2.3"));
        assert_eq!(json.get("name").and_then(|v| v.as_str()), Some("demo"));
        assert_eq!(json.get("version").and_then(|v| v.as_str()), Some("1.2.3"));
        assert_eq!(
            json.get("filename").and_then(|v| v.as_str()),
            Some("demo-1.2.3.tgz")
        );
        assert_eq!(json.get("entryCount").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(json.get("unpackedSize").and_then(|v| v.as_u64()), Some(42));
        assert!(json.get("shasum").and_then(|v| v.as_str()).is_some());
        assert!(
            json.get("integrity")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.starts_with("sha512-"))
        );
    }

    #[test]
    fn publish_normalizes_v_prefixed_semver_like_npm() {
        assert_eq!(normalize_publish_version("v2026.5.16"), "2026.5.16");
        assert_eq!(normalize_publish_version("1.2.3-beta.1"), "1.2.3-beta.1");
        assert_eq!(normalize_publish_version("not-semver"), "not-semver");
    }

    #[test]
    fn publish_body_uses_normalized_version_for_registry_metadata() {
        let mut archive = BuiltArchive {
            name: "@jdxcode/mise-linux-x64".to_string(),
            version: "v2026.5.16".to_string(),
            filename: "jdxcode-mise-linux-x64-v2026.5.16.tgz".to_string(),
            files: vec!["package.json".to_string()],
            unpacked_size: 42,
            tarball: b"archive bytes".to_vec(),
        };
        normalize_archive_for_publish(&mut archive);

        let manifest: PackageJson = serde_json::from_value(serde_json::json!({
            "name": "@jdxcode/mise-linux-x64",
            "version": "v2026.5.16"
        }))
        .unwrap();
        let body = build_publish_body(
            &archive,
            &manifest,
            "https://registry.npmjs.org/",
            "latest",
            Some("public"),
            None,
        )
        .unwrap();

        assert_eq!(archive.version, "2026.5.16");
        assert_eq!(archive.filename, "jdxcode-mise-linux-x64-2026.5.16.tgz");
        assert_eq!(body["dist-tags"]["latest"], "2026.5.16");
        assert!(body["versions"].get("2026.5.16").is_some());
        assert!(body["versions"].get("v2026.5.16").is_none());
        assert_eq!(body["versions"]["2026.5.16"]["version"], "2026.5.16");
        assert_eq!(
            body["versions"]["2026.5.16"]["_id"],
            "@jdxcode/mise-linux-x64@2026.5.16"
        );
    }

    #[test]
    fn publish_body_uses_scoped_attachment_key_and_tarball_uri() {
        // GitHub Packages rejects the flattened `scope-pkg` attachment
        // key with `no attachments present in packument`. The publish
        // body must key `_attachments` and the tarball URI by the
        // scope-preserving `@scope/pkg-<version>.tgz` form, even though
        // the on-disk pack filename flattens the scope.
        let archive = BuiltArchive {
            name: "@oisin-ee/momokaya-brand".to_string(),
            version: "0.1.2".to_string(),
            filename: "oisin-ee-momokaya-brand-0.1.2.tgz".to_string(),
            files: vec!["package.json".to_string()],
            unpacked_size: 42,
            tarball: b"archive bytes".to_vec(),
        };
        let manifest: PackageJson = serde_json::from_value(serde_json::json!({
            "name": "@oisin-ee/momokaya-brand",
            "version": "0.1.2"
        }))
        .unwrap();

        let body = build_publish_body(
            &archive,
            &manifest,
            "https://npm.pkg.github.com/",
            "latest",
            Some("restricted"),
            None,
        )
        .unwrap();

        let attachments = body["_attachments"].as_object().unwrap();
        assert!(attachments.contains_key("@oisin-ee/momokaya-brand-0.1.2.tgz"));
        assert!(!attachments.contains_key("oisin-ee-momokaya-brand-0.1.2.tgz"));
        assert_eq!(
            body["versions"]["0.1.2"]["dist"]["tarball"],
            "https://npm.pkg.github.com/@oisin-ee/momokaya-brand/-/@oisin-ee/momokaya-brand-0.1.2.tgz"
        );
    }

    #[test]
    fn publish_body_normalizes_string_repository() {
        let archive = BuiltArchive {
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            filename: "pkg-1.0.0.tgz".to_string(),
            files: vec!["package.json".to_string()],
            unpacked_size: 42,
            tarball: b"archive bytes".to_vec(),
        };
        let manifest: PackageJson = serde_json::from_value(serde_json::json!({
            "name": "pkg",
            "version": "1.0.0",
            "repository": "https://codeberg.org/acme/pkg.git"
        }))
        .unwrap();

        let body = build_publish_body(
            &archive,
            &manifest,
            "https://registry.example/",
            "latest",
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            body["versions"]["1.0.0"]["repository"],
            serde_json::json!({
                "type": "git",
                "url": "https://codeberg.org/acme/pkg.git"
            })
        );
    }

    #[test]
    fn publish_body_preserves_repository_object() {
        let archive = BuiltArchive {
            name: "pkg".to_string(),
            version: "1.0.0".to_string(),
            filename: "pkg-1.0.0.tgz".to_string(),
            files: vec!["package.json".to_string()],
            unpacked_size: 42,
            tarball: b"archive bytes".to_vec(),
        };
        let manifest: PackageJson = serde_json::from_value(serde_json::json!({
            "name": "pkg",
            "version": "1.0.0",
            "repository": {
                "type": "hg",
                "url": "https://example.com/acme/pkg"
            }
        }))
        .unwrap();

        let body = build_publish_body(
            &archive,
            &manifest,
            "https://registry.example/",
            "latest",
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            body["versions"]["1.0.0"]["repository"],
            serde_json::json!({
                "type": "hg",
                "url": "https://example.com/acme/pkg"
            })
        );
    }

    #[test]
    fn repository_url_normalizer_expands_npm_shorthands() {
        assert_eq!(
            normalize_repository_url("acme/pkg").as_deref(),
            Some("https://github.com/acme/pkg.git")
        );
        assert_eq!(
            normalize_repository_url("github:acme/pkg").as_deref(),
            Some("https://github.com/acme/pkg.git")
        );
        assert_eq!(
            normalize_repository_url("gitlab:platform/tools/pkg#main").as_deref(),
            Some("https://gitlab.com/platform/tools/pkg.git#main")
        );
        assert_eq!(
            normalize_repository_url("bitbucket:acme/pkg.git").as_deref(),
            Some("https://bitbucket.org/acme/pkg.git")
        );
    }

    #[test]
    fn repository_url_normalizer_preserves_explicit_urls() {
        assert_eq!(
            normalize_repository_url("https://codeberg.org/acme/pkg.git").as_deref(),
            Some("https://codeberg.org/acme/pkg.git")
        );
        assert_eq!(
            normalize_repository_url("git@github.com:acme/pkg.git").as_deref(),
            Some("git@github.com:acme/pkg.git")
        );
    }

    #[test]
    fn publish_archive_embeds_normalized_package_json_version() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"@jdxcode/mise-linux-x64","version":"v2026.5.16"}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("README.md"), "mise").unwrap();

        let (archive, _) = build_archive_for_publish(tmp.path()).unwrap();
        let gz = flate2::read::GzDecoder::new(archive.tarball.as_slice());
        let mut tar = tar::Archive::new(gz);
        let mut package_json = None;
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap() == std::path::Path::new("package/package.json") {
                let mut contents = String::new();
                std::io::Read::read_to_string(&mut entry, &mut contents).unwrap();
                package_json = Some(contents);
                break;
            }
        }
        let package_json: serde_json::Value =
            serde_json::from_str(&package_json.expect("package.json in tarball")).unwrap();

        assert_eq!(archive.version, "2026.5.16");
        assert_eq!(archive.filename, "jdxcode-mise-linux-x64-2026.5.16.tgz");
        assert_eq!(package_json["version"], "2026.5.16");
    }

    #[test]
    fn publish_archive_and_packument_resolve_catalog_and_workspace_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\ncatalog:\n  foo: ^2.3.4\n",
        )
        .unwrap();
        let app = tmp.path().join("packages/app");
        let lib = tmp.path().join("packages/lib");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(
            lib.join("package.json"),
            r#"{"name":"lib","version":"1.2.3"}"#,
        )
        .unwrap();
        std::fs::write(
            app.join("package.json"),
            r#"{"name":"catalog-publish","version":"1.0.0","dependencies":{"foo":"catalog:","lib":"workspace:^"}}"#,
        )
        .unwrap();

        let (archive, manifest) = build_archive_for_publish(&app).unwrap();
        let gz = flate2::read::GzDecoder::new(archive.tarball.as_slice());
        let mut tar = tar::Archive::new(gz);
        let mut package_json = None;
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap() == std::path::Path::new("package/package.json") {
                let mut contents = String::new();
                std::io::Read::read_to_string(&mut entry, &mut contents).unwrap();
                package_json = Some(contents);
                break;
            }
        }
        let package_json: serde_json::Value =
            serde_json::from_str(&package_json.expect("package.json in tarball")).unwrap();

        assert_eq!(package_json["dependencies"]["foo"], "^2.3.4");
        assert_eq!(package_json["dependencies"]["lib"], "^1.2.3");

        let body = build_publish_body(
            &archive,
            &manifest,
            "https://registry.example.test/",
            "latest",
            None,
            None,
        )
        .unwrap();
        assert_eq!(body["versions"]["1.0.0"]["dependencies"]["foo"], "^2.3.4");
        assert_eq!(body["versions"]["1.0.0"]["dependencies"]["lib"], "^1.2.3");
    }

    #[test]
    fn prebuilt_publish_archive_preserves_original_tarball_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"prebuilt","version":"1.2.3","files":["index.js"]}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("index.js"), "module.exports = 1").unwrap();

        let (packed, _) = build_archive_for_publish(tmp.path()).unwrap();
        let tarball_path = tmp.path().join("prebuilt-1.2.3.tgz");
        std::fs::write(&tarball_path, &packed.tarball).unwrap();
        let (loaded, manifest) = read_publish_tarball(&tarball_path).unwrap();

        assert_eq!(loaded.tarball, packed.tarball);
        assert_eq!(loaded.name, "prebuilt");
        assert_eq!(loaded.version, "1.2.3");
        assert_eq!(manifest.name.as_deref(), Some("prebuilt"));
        assert!(loaded.files.iter().any(|path| path == "package.json"));
        assert!(loaded.files.iter().any(|path| path == "index.js"));
    }

    #[test]
    fn prebuilt_publish_archive_requires_top_level_package_json() {
        let tmp = tempfile::tempdir().unwrap();
        let tarball_path = tmp.path().join("missing-manifest.tgz");
        write_test_tarball(&tarball_path, &[("package/index.js", b"export {}")]);

        let err = read_publish_tarball(&tarball_path).unwrap_err();
        assert!(
            err.to_string()
                .contains("archive has no top-level package.json"),
            "{err:?}"
        );
    }

    #[test]
    fn prebuilt_publish_archive_requires_manifest_version() {
        let tmp = tempfile::tempdir().unwrap();
        let tarball_path = tmp.path().join("missing-version.tgz");
        write_test_tarball(
            &tarball_path,
            &[("package/package.json", br#"{"name":"missing-version"}"#)],
        );

        let err = read_publish_tarball(&tarball_path).unwrap_err();
        assert!(
            err.to_string().contains("package.json has no `version`"),
            "{err:?}"
        );
    }

    #[test]
    fn prebuilt_publish_archive_rejects_non_gzip_input() {
        let tmp = tempfile::tempdir().unwrap();
        let tarball_path = tmp.path().join("plain-text.tgz");
        std::fs::write(&tarball_path, "not a gzip archive").unwrap();

        let err = read_publish_tarball(&tarball_path).unwrap_err();
        assert!(
            err.to_string().contains("input is not gzip-compressed"),
            "{err:?}"
        );
    }

    #[test]
    fn publish_config_name_renames_only_the_published_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{
                "name": "workspace-name",
                "version": "1.2.3",
                "publishConfig": {"name": "@scope/published-name"}
            }"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("README.md"), "renamed").unwrap();

        let manifest = PackageJson::from_path(&tmp.path().join("package.json")).unwrap();
        assert_eq!(manifest.name.as_deref(), Some("workspace-name"));
        assert_eq!(published_name(&manifest).unwrap(), "@scope/published-name");

        let (archive, _) = build_archive_for_publish(tmp.path()).unwrap();
        let gz = flate2::read::GzDecoder::new(archive.tarball.as_slice());
        let mut tar = tar::Archive::new(gz);
        let mut package_json = None;
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap() == std::path::Path::new("package/package.json") {
                let mut contents = String::new();
                std::io::Read::read_to_string(&mut entry, &mut contents).unwrap();
                package_json = Some(contents);
                break;
            }
        }
        let package_json: serde_json::Value =
            serde_json::from_str(&package_json.expect("package.json in tarball")).unwrap();

        assert_eq!(archive.name, "@scope/published-name");
        assert_eq!(archive.filename, "scope-published-name-1.2.3.tgz");
        assert_eq!(package_json["name"], "@scope/published-name");
        let on_disk = PackageJson::from_path(&tmp.path().join("package.json")).unwrap();
        assert_eq!(on_disk.name.as_deref(), Some("workspace-name"));
    }

    #[test]
    fn publish_json_outcomes_uses_array_only_for_multiple_packages() {
        let first = PublishOutcome {
            name: "one".to_string(),
            version: "1.0.0".to_string(),
            registry_url: "https://registry.npmjs.org/".to_string(),
            archive: None,
            status: PublishStatus::DryRun,
        };
        let second = PublishOutcome {
            name: "two".to_string(),
            version: "2.0.0".to_string(),
            registry_url: "https://registry.npmjs.org/".to_string(),
            archive: None,
            status: PublishStatus::DryRun,
        };

        let single = publish_outcomes_json(std::slice::from_ref(&first));
        assert_eq!(single.get("name").and_then(|v| v.as_str()), Some("one"));
        assert!(!single.is_array());

        let multiple = publish_outcomes_json(&[first, second]);
        assert_eq!(multiple.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn uri_key_matches_registry_helper() {
        // sanity: registry_uri_key_pub must produce the same shape
        // login/logout use, so tokens written by login are findable here.
        assert_eq!(
            registry_uri_key_pub("https://registry.npmjs.org/"),
            "//registry.npmjs.org/"
        );
    }

    #[test]
    fn publish_target_display_redacts_inline_registry_credentials() {
        let outcome = PublishOutcome {
            name: "@scope/pkg".to_string(),
            version: "1.0.0".to_string(),
            registry_url: "https://user:secret@registry.example/".to_string(),
            archive: None,
            status: PublishStatus::DryRun,
        };

        assert_eq!(
            dry_run_outcome_line(&outcome),
            "+ @scope/pkg@1.0.0 (dry run, would PUT to https://***@registry.example/@scope%2Fpkg)"
        );
    }
}
