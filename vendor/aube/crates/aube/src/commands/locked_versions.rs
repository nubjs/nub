//! `minimumReleaseAge` and `trustPolicy` for the versions a lockfile holds.
//! Another run picked those, before the settings were there or without them.

use super::install::settings::resolve_trust_check;
use super::release_age;
use crate::diagnostic::IntoDiagnostic;
use aube_lockfile::{LocalSource, LockedPackage, LockfileGraph};
use aube_registry::{NetworkMode, RegistryPackage};
use aube_resolver::{
    LISTED, LockedCheck, LockedFindings, LockedVersion, MinimumReleaseAge, TrustCheck,
    TrustEvidence, TrustRules, listed, warn_undated,
};
use aube_settings::{ResolveCtx, resolved};
use aube_store::Store;
use aube_util::named_registry::plain_version;
use miette::miette;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinSet;

/// What an install does with the versions in its lockfile.
pub(crate) enum LockedPolicy {
    /// Takes them as they are, and picks new ones after the limit has changed.
    Unchecked,
    /// Takes them as they are, always.
    Trusted,
    Checked {
        limit: Option<MinimumReleaseAge>,
        trust: Option<TrustCheck>,
        /// See [`LockedCheck::needs_times`].
        needs_times: bool,
    },
}

impl LockedPolicy {
    pub(crate) fn resolve(ctx: &ResolveCtx<'_>) -> miette::Result<Self> {
        let engine = aube_util::engine_context();
        if engine.npm_release_age {
            return Ok(Self::Trusted);
        }
        if !engine.checks_locked_versions {
            return Ok(Self::Unchecked);
        }
        // Only a limit that somebody set. pnpm checks its built-in day as well,
        // which costs every fresh CI install a request per package, and stops
        // the ones that take an update on the day it is released.
        let set_by_somebody = ResolveCtx {
            embedder_defaults: &[("minimumReleaseAge".to_string(), "0".to_string())],
            ..*ctx
        };
        let is_limited = resolved::minimum_release_age(&set_by_somebody) != 0;
        if resolved::trust_lockfile(ctx) {
            return Ok(if is_limited {
                Self::Trusted
            } else {
                Self::Unchecked
            });
        }
        let limit = release_age::resolve(ctx, None)?.filter(|_| is_limited);
        // Nub's own check is for the versions it picks.
        let trust = resolve_trust_check(ctx).filter(|check| check.rules != TrustRules::BuiltIn);
        Ok(match (&limit, &trust) {
            (None, None) => Self::Unchecked,
            _ => Self::Checked {
                limit,
                trust,
                needs_times: !release_age::admits_undated(ctx),
            },
        })
    }

    pub(crate) fn checks(&self) -> bool {
        matches!(self, Self::Checked { .. })
    }

    /// Whether the versions stay after the limit has changed.
    pub(crate) fn keeps_versions(&self) -> bool {
        match self {
            Self::Unchecked => false,
            Self::Trusted => true,
            Self::Checked { limit, .. } => limit.is_some(),
        }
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
        let LockedPolicy::Checked {
            limit,
            trust,
            needs_times,
        } = policy
        else {
            return Self(None);
        };
        let Some(locked) = locked else {
            return Self(None);
        };
        let client = super::make_client(cwd).with_network_mode(network_mode);
        // By the registry that is asked for it, also where the lockfile has another's.
        let misplaced = super::misplaced_packages(cwd, locked).into_iter();
        let misplaced: BTreeMap<&str, _> = misplaced
            .map(|it| (it.locked.dep_path.as_str(), it.registry))
            .collect();
        let registry_of = |package: &LockedPackage| {
            let name = package.registry_name();
            if let Some(registry) = misplaced.get(package.dep_path.as_str()) {
                return Some(RegistryPackage::named(name, registry.clone()));
            }
            // An address outside the configured registry can be a named one's without a
            // dependency that says so, as what a proxy hands out.
            let address = package.tarball_url.as_deref();
            let holder = address.and_then(|url| client.named_registry_of(name, url));
            match (package.named_registry(), holder) {
                (None, Some(registry)) => Some(RegistryPackage::named(name, registry.clone())),
                // The install says of a registry that isn't declared.
                _ => super::locked_package(&client, package).ok(),
            }
        };
        let (store, linked) = match links(locked) {
            Some((store, graph)) => {
                let linked = registry_packages(&graph).map(LockedPackage::registry_key);
                (Some(store), linked.collect())
            }
            None => (None, BTreeSet::new()),
        };
        let versions = registry_packages(locked)
            .filter_map(|package| {
                Some(LockedVersion {
                    package: registry_of(package)?,
                    version: package.version.clone(),
                    integrity: package.integrity.clone(),
                    tarball_url: package.tarball_url.clone(),
                    linked: linked.contains(&package.registry_key()),
                })
            })
            .collect();
        let check = Arc::new(LockedCheck {
            client: Arc::new(client),
            cache_dir: super::resolved_cache_dir_with_ctx(cwd, ctx),
            store,
            limit: limit.clone(),
            trust: trust.clone(),
            needs_times: *needs_times,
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

    /// The versions that don't pass, as `name@1.0.0`, for a command that picks others in
    /// their place.
    pub(crate) async fn refused(self) -> miette::Result<BTreeSet<String>> {
        let Some(Running {
            check, mut lookups, ..
        }) = self.0
        else {
            return Ok(BTreeSet::new());
        };
        let Some(done) = lookups.join_next().await else {
            return Ok(BTreeSet::new());
        };
        let mut findings = done.into_diagnostic()?;
        warn_undated(
            check.limit.is_some(),
            check.trust.is_some(),
            &findings.undated,
        );
        // A limit that gives way for want of an older version does so for want of a
        // registry too.
        let gives_way = check.limit.as_ref().is_some_and(|limit| !limit.strict);
        if let Some(failure) = findings.failure.as_ref().filter(|_| gives_way) {
            let unknown = std::mem::take(&mut findings.unknown);
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_LOCKFILE_CONVERSION_INCOMPLETE,
                "minimumReleaseAge wasn't checked for {}: {failure}",
                count(unknown.len())
            );
        }
        let specs = (findings.too_young.keys())
            .chain(&findings.unknown)
            .chain(findings.downgraded.keys())
            .chain(&findings.unjudged);
        Ok(specs.map(|spec| without_registry(spec)).collect())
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
        }
        check.keep_downloaded(findings);

        // In loose mode the resolver lets a young version in when a range has no
        // other, and the embedder excludes it once the command is through.
        let picked: BTreeSet<String> = aube_util::age_gated_fallback_picks()
            .into_iter()
            .map(|(name, version)| format!("{name}@{version}"))
            .collect();
        // Without the registries: a finding names the one that was asked, which isn't
        // always the one in the package's key.
        let kept: Option<BTreeSet<String>> =
            result.map(|graph| registry_packages(graph).map(spec_of).collect());
        let held = |spec: &String| {
            let spec = without_registry(spec);
            kept.as_ref().is_none_or(|kept| kept.contains(&spec))
        };
        // Said once, though this runs again after the downloads.
        let undated = std::mem::take(&mut findings.undated);
        warn_undated(
            check.limit.is_some(),
            check.trust.is_some(),
            &undated.into_iter().filter(held).collect(),
        );
        let minutes = check.limit.as_ref().map_or(0, |age| age.limit.minutes());
        let failure = findings.failure.as_ref();
        let failure = failure.map_or(String::new(), |failure| format!("\n{failure}"));
        let too_young: Vec<_> = findings
            .too_young
            .iter()
            .filter(|(spec, _)| held(spec) && !picked.contains(&without_registry(spec)))
            .collect();
        if !too_young.is_empty() {
            let are = if too_young.len() == 1 { "is" } else { "are" };
            let lines = too_young
                .iter()
                .map(|(spec, time)| format!("{}, published {time}", without_registry(spec)));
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
            .filter(|spec| held(spec) && !picked.contains(&without_registry(spec)))
            .cloned()
            .collect();
        if !unknown.is_empty() {
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_MINIMUM_RELEASE_AGE_VIOLATION,
                help = "set `trustLockfile: true` to install the lockfile without this check",
                "can't check minimumReleaseAge ({minutes} minutes) for {} in the lockfile, \
                 because the publish time isn't known:\n  {}{failure}",
                count(unknown.len()),
                listed(unknown.into_iter(), "\n  ")
            ));
        }

        let downgraded: Vec<_> = findings
            .downgraded
            .iter()
            .filter(|(spec, _)| held(spec))
            .collect();
        if !downgraded.is_empty() {
            let have = if downgraded.len() == 1 { "has" } else { "have" };
            let lines = downgraded.iter().map(|(spec, found)| {
                let evidence = found.current_evidence;
                let evidence = evidence.map_or("no evidence", TrustEvidence::label);
                let (before, prior) = (&found.prior_version, found.prior_evidence.label());
                let spec = without_registry(spec);
                format!("{spec}: {evidence}, after {prior} on {before}")
            });
            let update = update_of(downgraded.iter().map(|(spec, _)| *spec));
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_TRUST_DOWNGRADE,
                help = format!(
                    "this can mean that somebody else published it, so look into it first. To \
                     move to another version, run `{update}`. To keep a version, add it to \
                     `trustPolicyExclude`, or set `trustLockfile: true` to install the lockfile \
                     without this check"
                ),
                "{} in the lockfile {have} weaker evidence of who published it than an earlier \
                 release (trustPolicy: no-downgrade):\n  {}",
                count(downgraded.len()),
                listed(lines, "\n  ")
            ));
        }
        let unjudged: Vec<_> = findings
            .unjudged
            .iter()
            .filter(|spec| held(spec))
            .cloned()
            .collect();
        if !unjudged.is_empty() {
            return Err(miette!(
                code = aube_codes::errors::ERR_AUBE_TRUST_MISSING_TIME,
                help = "set `trustLockfile: true` to install the lockfile without this check",
                "can't check trustPolicy for {} in the lockfile, because the publish history \
                 isn't known:\n  {}{failure}",
                count(unjudged.len()),
                listed(unjudged.into_iter(), "\n  ")
            ));
        }
        Ok(())
    }
}

/// The whole check at once, for a command that goes on to install `locked`.
pub(crate) async fn check_locked_versions(
    cwd: &Path,
    locked: &LockfileGraph,
) -> miette::Result<()> {
    let network_mode = super::global_network_mode();
    let mut gate = super::with_settings_ctx(cwd, |ctx| {
        let policy = LockedPolicy::resolve(ctx)?;
        let locked = Some(locked);
        Ok::<_, miette::Report>(LockedGate::start(
            &policy,
            cwd,
            ctx,
            network_mode,
            locked,
            |_| None,
        ))
    })?;
    gate.pass(None).await
}

/// Whether downloading a package from `source` runs its scripts, which a
/// refused lockfile must not get to.
pub(crate) fn runs_scripts_when_fetched(source: &LocalSource) -> bool {
    source.is_git_prepared() || matches!(source, LocalSource::Exec(_))
}

/// The packages of `graph` that a registry has a publish time for. A bundled one comes in
/// the archive of another.
pub(crate) fn registry_packages(graph: &LockfileGraph) -> impl Iterator<Item = &LockedPackage> {
    let packages = graph.packages.values();
    packages.filter(|package| package.local_source.is_none() && !package.in_bundle)
}

pub(crate) fn spec_of(package: &LockedPackage) -> String {
    format!("{}@{}", package.registry_name(), package.version)
}

/// `name@1.0.0` of `name@work:1.0.0`, which is how a rule names either.
fn without_registry(spec: &str) -> String {
    let (name, version) = spec.rsplit_once('@').unwrap_or((spec, ""));
    format!("{name}@{}", plain_version(version))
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
