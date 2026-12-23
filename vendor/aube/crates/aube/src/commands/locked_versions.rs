//! `minimumReleaseAge` for the versions a lockfile holds. Another run picked
//! those, before the limit was set or without it.

use super::install::settings::resolve_minimum_release_age;
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use aube_registry::NetworkMode;
use aube_resolver::{LockedCheck, LockedFindings, LockedVersion, MinimumReleaseAge};
use aube_settings::{ResolveCtx, resolved};
use aube_store::Store;
use miette::{IntoDiagnostic, miette};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Versions an error lists, as in pnpm.
const LISTED: usize = 20;

/// What an install does with the versions in its lockfile.
pub(crate) enum LockedPolicy {
    /// Takes them as they are, and picks new ones after the limit has changed.
    Unchecked,
    /// Takes them as they are, always.
    Trusted,
    Checked(MinimumReleaseAge),
}

impl LockedPolicy {
    pub(crate) fn resolve(ctx: &ResolveCtx<'_>) -> Self {
        if !aube_util::engine_context().checks_locked_versions {
            return Self::Unchecked;
        }
        // Only a limit that somebody set. pnpm checks its built-in day as well,
        // which costs every fresh CI install a request per package, and stops
        // the ones that take an update on the day it is released.
        let set_by_somebody = ResolveCtx {
            embedder_defaults: &[("minimumReleaseAge".to_string(), "0".to_string())],
            ..*ctx
        };
        if resolved::minimum_release_age(&set_by_somebody) == 0 {
            return Self::Unchecked;
        }
        if resolved::trust_lockfile(ctx) {
            return Self::Trusted;
        }
        resolve_minimum_release_age(ctx, None).map_or(Self::Unchecked, Self::Checked)
    }
}

/// The check of a lockfile's versions, beside whatever the command does until
/// [`Self::pass`]. Dropping it stops the lookups.
pub(crate) struct LockedGate(Option<Running>);

struct Running {
    check: Arc<LockedCheck>,
    lookups: JoinSet<LockedFindings>,
    /// Whether every version passes, once the lookups are through.
    all_pass: watch::Receiver<Option<bool>>,
    findings: LockedFindings,
}

impl LockedGate {
    /// Looks up every version of `locked`. `links` is the store and the part of
    /// the lockfile that this command links from it.
    pub(crate) fn start(
        policy: &LockedPolicy,
        cwd: &Path,
        ctx: &ResolveCtx<'_>,
        network_mode: NetworkMode,
        locked: Option<&LockfileGraph>,
        links: impl FnOnce(&LockfileGraph) -> Option<(Arc<Store>, LockfileGraph)>,
    ) -> Self {
        let (LockedPolicy::Checked(limit), Some(locked)) = (policy, locked) else {
            return Self(None);
        };
        let client = super::make_client(cwd).with_network_mode(network_mode);
        for package in registry_packages(locked) {
            let name = package.registry_name();
            let url = package.tarball_url.as_deref();
            if let Some(registry) = url.and_then(|url| client.named_registry_of(name, url)) {
                client.record_named_route(name.to_string(), registry.to_string());
            }
        }
        for package in super::misplaced_packages(cwd, locked) {
            let name = package.locked.registry_name();
            client.record_named_route(name.to_string(), package.registry);
        }
        let (store, linked) = match links(locked) {
            Some((store, graph)) => (Some(store), registry_packages(&graph).map(spec).collect()),
            None => (None, BTreeSet::new()),
        };
        let versions = registry_packages(locked)
            .map(|package| LockedVersion {
                name: package.registry_name().to_string(),
                version: package.version.clone(),
                integrity: package.integrity.clone(),
                tarball_url: package.tarball_url.clone(),
                linked: linked.contains(&spec(package)),
            })
            .collect();
        let check = Arc::new(LockedCheck {
            client: Arc::new(client),
            cache_dir: super::resolved_cache_dir_with_ctx(cwd, ctx),
            store,
            limit: limit.clone(),
        });
        let (settled, all_pass) = watch::channel(None);
        let findings = check.clone().run(versions);
        let mut lookups = JoinSet::new();
        lookups.spawn(async move {
            let findings = findings.await;
            let _ = settled.send(Some(findings.all_pass()));
            findings
        });
        Self(Some(Running {
            check,
            lookups,
            all_pass,
            findings: LockedFindings::default(),
        }))
    }

    /// Whether there is anything to wait for.
    pub(crate) fn is_running(&self) -> bool {
        self.0.is_some()
    }

    /// Whether every version passes, for work beside [`Self::pass`] that writes
    /// into the project.
    pub(crate) fn cleared(&self) -> impl Future<Output = bool> + Send + use<> {
        let all_pass = self.0.as_ref().map(|running| running.all_pass.clone());
        async move {
            let Some(mut all_pass) = all_pass else {
                return true;
            };
            let settled = all_pass.wait_for(Option::is_some).await;
            settled.is_ok_and(|all_pass| *all_pass == Some(true))
        }
    }

    /// Waits for the lookups, and refuses the command if a version that doesn't
    /// pass is still in `result`, the new lockfile, or in the old one if that
    /// stays. Called again after the downloads, it keeps what they prove.
    pub(crate) async fn pass(&mut self, result: Option<&LockfileGraph>) -> miette::Result<()> {
        let Some(Running {
            check,
            lookups,
            findings,
            ..
        }) = &mut self.0
        else {
            return Ok(());
        };
        if let Some(done) = lookups.join_next().await {
            *findings = done.into_diagnostic()?;
            if !findings.undated.is_empty() {
                tracing::warn!(
                    code = aube_codes::warnings::WARN_AUBE_RELEASE_AGE_MISSING_TIME,
                    "minimumReleaseAge wasn't checked for {}, because the registry keeps no \
                     publish times",
                    listed(findings.undated.iter().cloned(), ", ")
                );
            }
        }
        check.keep_downloaded(findings);

        // In loose mode the resolver lets a young version in when a range has no
        // other, and the embedder excludes it once the command is through.
        let picked: BTreeSet<String> = aube_util::age_gated_fallback_picks()
            .into_iter()
            .map(|(name, version)| format!("{name}@{version}"))
            .collect();
        let kept: Option<BTreeSet<String>> =
            result.map(|graph| registry_packages(graph).map(spec).collect());
        let held = |spec: &String| {
            !picked.contains(spec) && kept.as_ref().is_none_or(|kept| kept.contains(spec))
        };
        let minutes = check.limit.minutes;
        let too_young: Vec<_> = findings
            .too_young
            .iter()
            .filter(|(spec, _)| held(spec))
            .collect();
        if !too_young.is_empty() {
            let are = if too_young.len() == 1 { "is" } else { "are" };
            let lines = too_young
                .iter()
                .map(|(spec, time)| format!("{spec}, published {time}"));
            let update = update_of(too_young.iter().map(|(spec, _)| *spec));
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_MINIMUM_RELEASE_AGE_VIOLATION,
                help = format!(
                    "to move to an older version, run `{update}`. To keep a version, add it to \
                     `minimumReleaseAgeExclude`, or set `trustLockfile: true` to install the \
                     lockfile without this check"
                ),
                "{} in the lockfile {are} younger than minimumReleaseAge ({minutes} minutes):\n  {}",
                count(too_young.len()),
                listed(lines, "\n  ")
            ));
        }
        let unknown: Vec<_> = findings
            .unknown
            .iter()
            .filter(|spec| held(spec))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            let failure = findings
                .failure
                .as_ref()
                .map_or(String::new(), |failure| format!("\n{failure}"));
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_MINIMUM_RELEASE_AGE_VIOLATION,
                help = "set `trustLockfile: true` to install the lockfile without this check",
                "can't check minimumReleaseAge ({minutes} minutes) for {} in the lockfile, \
                 because the publish time isn't known:\n  {}{failure}",
                count(unknown.len()),
                listed(unknown.into_iter(), "\n  ")
            ));
        }
        Ok(())
    }
}

/// The whole check at once, for a command that goes on to install `locked`.
pub(crate) async fn check_locked_versions(
    cwd: &Path,
    network_mode: NetworkMode,
    locked: &LockfileGraph,
) -> miette::Result<()> {
    let mut gate = super::with_settings_ctx(cwd, |ctx| {
        let policy = LockedPolicy::resolve(ctx);
        LockedGate::start(&policy, cwd, ctx, network_mode, Some(locked), |_| None)
    });
    gate.pass(None).await
}

/// Whether downloading a package from `source` runs its scripts, which a
/// refused lockfile must not get to.
pub(crate) fn runs_scripts_when_fetched(source: &LocalSource) -> bool {
    source.is_git_prepared() || matches!(source, LocalSource::Exec(_))
}

fn registry_packages(graph: &LockfileGraph) -> impl Iterator<Item = &LockedPackage> {
    let packages = graph.packages.values();
    packages.filter(|package| package.local_source.is_none())
}

fn spec(package: &LockedPackage) -> String {
    format!("{}@{}", package.registry_name(), package.version)
}

/// The command that moves these packages to other versions.
fn update_of<'a>(specs: impl Iterator<Item = &'a String>) -> String {
    let name = |spec: &'a String| {
        spec.rsplit_once('@')
            .map_or(spec.as_str(), |(name, _)| name)
    };
    let names: BTreeSet<&str> = specs.map(name).collect();
    let names = if names.len() > LISTED {
        "<package>".to_string()
    } else {
        Vec::from_iter(names).join(" ")
    };
    aube_util::cmd(&format!("update {names}"))
}

fn count(versions: usize) -> String {
    pluralizer::pluralize("version", versions as isize, true)
}

fn listed(lines: impl ExactSizeIterator<Item = String>, separator: &str) -> String {
    let more = lines.len().saturating_sub(LISTED);
    let mut lines: Vec<String> = lines.take(LISTED).collect();
    if more > 0 {
        lines.push(format!("…and {more} more"));
    }
    lines.join(separator)
}
