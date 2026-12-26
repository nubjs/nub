//! Supply-chain gates that run at the top of `aube add`.
//!
//! Four checks, layered by signal strength. Registry existence is confirmed
//! before the heuristic checks can warn or prompt.
//!
//! 1. **OSV `MAL-*` advisory check** — hard block via
//!    `ERR_AUBE_MALICIOUS_PACKAGE`. Confirmed malicious advisories
//!    aren't a judgement call. Default fails open on a fetch error
//!    (so offline workflows still install); `advisoryCheck=required`
//!    flips that to fail closed for hardened CI. Only FULL exact pins
//!    (`name@x.y.z`) are version-checked here pre-resolve; bare /
//!    dist-tag / range specs are left for the post-resolve transitive
//!    gate so a name-only hit can't reject a patched popular package
//!    (see `run_gates`).
//!
//! 2. **Popular-name similarity** — namespace-aware edit-distance
//!    comparison against the top 100,000 npm packages catches names
//!    designed to look like an established dependency. Packages in the
//!    same scope are not compared because a scope is an owned namespace;
//!    different scopes are compared in full. A name the corpus itself
//!    lists is cleared outright, and the gate is skipped on a build whose
//!    corpus is not the real download-ranked one (see
//!    `find_similar_package_name` and `similar_name_gate`).
//!
//! 3. **Weekly-downloads floor** — interactive confirm prompt below
//!    the threshold, hard refusal in non-interactive contexts unless
//!    `--allow-low-downloads` is passed. Catches typosquats and
//!    impersonations that haven't been reported to OSV yet. The
//!    `allowedUnpopularPackages` setting (glob patterns) bypasses
//!    this gate for opted-in names, leaving the OSV check intact.
//!
//! 4. **Package-name age** — applies `minimumPackageAge` to the
//!    registry's `time.created` timestamp. This closes the
//!    slopsquatting window where an attacker registers a plausible
//!    AI-hallucinated name immediately before a victim installs it.
//!
//! The gate fires only on the names the user typed for *registry*
//! packages — git/local/workspace/jsr/aliased specs all skip these
//! checks because the public-registry signal doesn't apply. Names
//! whose resolved registry isn't `registry.npmjs.org` (per
//! `NpmConfig::is_public_npmjs`) are filtered out upstream in
//! `registry_bound_inputs_for_supply_chain`.

use aube_codes::errors::{
    ERR_AUBE_ADVISORY_CHECK_FAILED, ERR_AUBE_LOW_DOWNLOAD_PACKAGE, ERR_AUBE_MALICIOUS_PACKAGE,
    ERR_AUBE_NEW_PACKAGE_NAME, ERR_AUBE_PACKAGE_AGE_CHECK_FAILED, ERR_AUBE_PACKAGE_NOT_FOUND,
    ERR_AUBE_SIMILAR_PACKAGE_NAME,
};
use aube_codes::warnings::{
    WARN_AUBE_ADVISORY_CHECK_FAILED, WARN_AUBE_LOW_DOWNLOAD_PACKAGE, WARN_AUBE_NEW_PACKAGE_NAME,
    WARN_AUBE_OSV_BLOOM_REFRESH_FAILED, WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
    WARN_AUBE_SIMILAR_PACKAGE_NAME,
};
use aube_registry::RegistryPackage;
use aube_registry::osv_bloom_client::OsvBloomClient;
use aube_registry::osv_mirror::OsvMirror;
use aube_registry::supply_chain::{
    DownloadCount, MaliciousAdvisory, advisory_url, fetch_malicious_advisories_versioned,
    fetch_weekly_downloads_with,
};
use aube_settings::resolved::{AdvisoryBloomCheck, AdvisoryCheck, AdvisoryCheckOnInstall};
use futures_util::future::join_all;
use miette::miette;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

/// Which reputation gates this invocation was told to skip. Each gate has a
/// flag named after it, so a refusal can point at the one that clears it and
/// leave the other two standing: a name that both resembles a popular package
/// and was registered last week should have to answer for both.
///
/// `--allow-low-downloads` predates the split and keeps clearing all three,
/// because scripts have relied on that since the gates shipped.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReputationOverrides {
    pub(crate) similar_name: bool,
    pub(crate) new_name: bool,
    pub(crate) low_downloads: bool,
}

#[derive(Clone)]
pub(crate) struct ReputationPolicy<'a> {
    pub(crate) overrides: ReputationOverrides,
    pub(crate) prompt: LowDownloadPrompt,
    pub(crate) minimum_package_age_minutes: u64,
    pub(crate) registry_client: &'a aube_registry::client::RegistryClient,
    pub(crate) packument_cache: &'a Path,
    pub(crate) full_packument_cache: &'a Path,
}

#[derive(Debug, Clone)]
pub(crate) enum LowDownloadPrompt {
    Terminal,
    Host(crate::commands::install::InstallControl),
}

/// Run the supply-chain gates against the registry-bound specs the
/// user passed to `aube add`. Inputs should already be filtered to
/// packages that resolve via the public npm registry — workspace, git,
/// and local specs are not in scope.
///
/// Only FULL exact pins (`name@x.y.z`) get a pre-resolve OSV block here,
/// via OSV's version-aware query. Bare / dist-tag / partial-range specs
/// are deliberately NOT name-blocked at this stage: a name-only OSV query
/// flags a package whenever *some* version is malicious, which wrongly
/// rejects a popular package whose malicious version has since been
/// patched (e.g. axios's MAL-2026-2307 covers only 0.30.4 + 1.14.1 while
/// `aube add axios` resolves to a clean 1.18.1). The resolver hasn't run
/// yet, so there's no concrete version to check — the authoritative block
/// for these specs is the post-resolve transitive OSV gate
/// (`run_transitive_osv_gate`, version-aware over the full resolved
/// graph), which still catches an all-versions typosquat (it resolves to
/// a malicious version) and a bare install whose resolved version is
/// itself malicious.
///
/// `reputation_policy` controls the per-invocation overrides
/// ([`ReputationOverrides`]) and whether the caller permits a terminal
/// prompt or delegates confirmation to an embedding host.
///
/// `allowed_unpopular_globs` are the `allowedUnpopularPackages`
/// setting entries: full-name globs that exempt matching names from
/// the similar-name, package-age, and downloads gates. The advisory
/// check still runs against every package regardless — exempting
/// confirmed-malicious advisories is not what this list is for.
pub(crate) async fn run_gates(
    exact_advisory_pairs: &[(String, String)],
    download_names: &[String],
    advisory_check: AdvisoryCheck,
    low_download_threshold: u64,
    reputation_policy: ReputationPolicy<'_>,
    allowed_unpopular_globs: &[String],
) -> miette::Result<()> {
    if exact_advisory_pairs.is_empty() && download_names.is_empty() {
        return Ok(());
    }
    let overrides = reputation_policy.overrides;
    let gated_reputation_names = if overrides.low_downloads {
        Vec::new()
    } else {
        download_names_to_gate(download_names, allowed_unpopular_globs)
    };
    // One lightweight client shared across OSV and downloads probes.
    // Package age uses the standard RegistryClient supplied by the
    // caller so it shares full-packument caching and retry policy with
    // the resolver.
    //
    // Builder failure (TLS init, no root certs, etc.) routes through
    // the same `advisoryCheck` policy `osv_gate_versioned` applies to HTTP
    // failures: under `Required` it's a hard fail with
    // `ERR_AUBE_ADVISORY_CHECK_FAILED`; otherwise OSV/download probes
    // are skipped while the independent package-age gate still runs.
    // Neither `--offline` nor a sandbox that has declared the network off (Codex
    // sets `CODEX_SANDBOX_NETWORK_DISABLED=1`) can answer a probe; skipping
    // saves the failed request and the warning it would print. `Required`
    // still fails, exactly as an unreachable OSV would.
    let network_mode = reputation_policy.registry_client.network_mode();
    let network_off = network_mode == aube_registry::NetworkMode::Offline
        || aube_util::agent_sandbox::network_disabled();
    if network_off && matches!(advisory_check, AdvisoryCheck::Required) {
        return Err(miette!(
            code = ERR_AUBE_ADVISORY_CHECK_FAILED,
            "the network is off and `advisoryCheck = required` is set"
        ));
    }
    let probe_client = match aube_registry::supply_chain::build_probe_client() {
        Ok(_) if network_off => {
            tracing::debug!("the network is off; skipping OSV and downloads probes");
            None
        }
        Ok(client) => Some(client),
        Err(e) => {
            if matches!(advisory_check, AdvisoryCheck::Off) {
                tracing::debug!(
                    "supply-chain probe client init failed; OSV is off, skipping downloads probe: {e}"
                );
            } else {
                tracing::warn!(
                    code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                    "supply-chain probe client init failed: {e}"
                );
                if matches!(advisory_check, AdvisoryCheck::Required) {
                    return Err(miette!(
                        code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                        "supply-chain probe client could not be initialised and `advisoryCheck = required` is set: {e}"
                    ));
                }
            }
            None
        }
    };
    if let Some(client) = &probe_client {
        osv_gate_versioned(
            client,
            exact_advisory_pairs,
            advisory_check,
            "refusing to add malicious package(s):",
        )
        .await?;
    }
    if !gated_reputation_names.is_empty() {
        let cutoff = (reputation_policy.minimum_package_age_minutes > 0 && !overrides.new_name)
            .then(|| aube_resolver::MinimumReleaseAge {
                limit: aube_resolver::AgeLimit::Minutes(
                    reputation_policy.minimum_package_age_minutes,
                ),
                ..Default::default()
            })
            .and_then(|age| age.cutoff());
        let package_created = package_metadata_gate(
            reputation_policy.registry_client,
            reputation_policy.packument_cache,
            reputation_policy.full_packument_cache,
            &gated_reputation_names,
            cutoff.is_some(),
        )
        .await?;
        if !overrides.similar_name {
            similar_name_gate(&gated_reputation_names, &reputation_policy.prompt).await?;
        }
        if let Some(cutoff) = cutoff.as_deref() {
            package_age_gate(
                &package_created,
                reputation_policy.minimum_package_age_minutes,
                cutoff,
                &reputation_policy.prompt,
            )
            .await?;
        }
        if low_download_threshold > 0
            && let Some(client) = &probe_client
        {
            downloads_gate(
                client,
                &gated_reputation_names,
                low_download_threshold,
                &reputation_policy.prompt,
            )
            .await?;
        }
    }
    Ok(())
}

/// Confirm every registry-bound name exists before emitting heuristic
/// reputation warnings. The fetched packument lands in the same cache format
/// the add resolver reads next, so this changes ordering without adding a
/// second HTTP request. When the age policy is active, the full packument also
/// supplies its creation timestamp for the age gate that retains its original
/// position after the similarity check.
///
/// Under `--offline`, a package the cache lacks is left out here: the lookup of
/// its version reports it.
async fn package_metadata_gate(
    client: &aube_registry::client::RegistryClient,
    packument_cache: &Path,
    full_packument_cache: &Path,
    names: &[String],
    needs_time: bool,
) -> miette::Result<Vec<(String, String)>> {
    if !needs_time {
        // Corgi packuments are deliberately small. Fetch them concurrently so
        // adding several packages does not serialize one registry round trip
        // per name, then inspect errors in input order for deterministic output.
        let results = join_all(names.iter().map(|name| async move {
            client
                .fetch_packument_cached(&RegistryPackage::configured(name), packument_cache)
                .await
                .map(drop)
        }))
        .await;
        for result in results {
            match result {
                Ok(()) | Err(aube_registry::Error::Offline(_)) => {}
                Err(error) => return Err(package_lookup_error(error)),
            }
        }
        return Ok(Vec::new());
    }

    let mut package_created = Vec::with_capacity(names.len());
    for name in names {
        // Packuments can be large. Fetch sequentially so a multi-package add
        // never retains several response bodies at once.
        let result = client
            .fetch_packument_with_time_cached(
                &RegistryPackage::configured(name),
                full_packument_cache,
            )
            .await;
        if !matches!(result, Err(aube_registry::Error::Offline(_))) {
            package_created.push((name.clone(), verified_package_created(name, result)?));
        }
    }
    Ok(package_created)
}

async fn package_age_gate(
    package_created: &[(String, String)],
    minimum_age_minutes: u64,
    cutoff: &str,
    prompt: &LowDownloadPrompt,
) -> miette::Result<()> {
    for (name, created) in package_created {
        if !is_new_package_name(created, cutoff) {
            continue;
        }
        tracing::warn!(
            code = WARN_AUBE_NEW_PACKAGE_NAME,
            "{name}: package name was first published at {created}"
        );
        if !confirm_new_package(prompt, name, created, minimum_age_minutes).await? {
            return Err(miette!(
                code = ERR_AUBE_NEW_PACKAGE_NAME,
                "user aborted `{} {name}`",
                aube_util::cmd("add")
            ));
        }
    }
    Ok(())
}

fn package_lookup_error(error: aube_registry::Error) -> miette::Report {
    match error {
        aube_registry::Error::NotFound(name) => package_not_found_error(name),
        error => miette::Report::new(error),
    }
}

pub(crate) fn package_not_found_error(name: String) -> miette::Report {
    let corpus = aube_resolver::popular_package_names_are_ranked()
        .then(aube_resolver::popular_package_names);
    package_not_found_error_with_corpus(name, corpus)
}

pub(crate) fn package_not_found_error_with_corpus(
    name: String,
    corpus: Option<&str>,
) -> miette::Report {
    if let Some(suggestion) = corpus.and_then(|corpus| find_similar_package_name(&name, corpus)) {
        miette!(
            code = ERR_AUBE_PACKAGE_NOT_FOUND,
            "package not found: {name}; did you mean {}?",
            suggestion.name
        )
    } else {
        miette!(
            code = ERR_AUBE_PACKAGE_NOT_FOUND,
            "package not found: {name}"
        )
    }
}

fn verified_package_created(
    name: &str,
    result: Result<aube_registry::Packument, aube_registry::Error>,
) -> miette::Result<String> {
    match result {
        Ok(packument) => packument.time.get("created").cloned().ok_or_else(|| {
            miette!(
                code = ERR_AUBE_PACKAGE_AGE_CHECK_FAILED,
                "npm did not return a creation timestamp for {name}; refusing to bypass `minimumPackageAge`"
            )
        }),
        Err(error @ aube_registry::Error::NotFound(_)) => Err(package_lookup_error(error)),
        Err(error) => Err(miette!(
            code = ERR_AUBE_PACKAGE_AGE_CHECK_FAILED,
            "could not verify the package-name age for {name}; refusing to bypass `minimumPackageAge`: {error}"
        )),
    }
}

fn is_new_package_name(created: &str, cutoff: &str) -> bool {
    created > cutoff
}

/// Single entry point for the post-resolve OSV `MAL-*` routing
/// `install::run` uses from both lockfile branches.
///
/// Pre-PR the routing block was inline in the no-lockfile (Err)
/// match arm only, so `aube ci` and any `aube install` that
/// matched the lockfile cleanly silently skipped OSV entirely —
/// `advisoryCheckEveryInstall = true` and `advisoryCheckOnInstall`
/// were designed for exactly that path. Extracted here so both
/// arms call the same helper and the routing table actually
/// applies to every install entry point.
///
/// Decision table:
/// - `fresh_resolution || osv_transitive_check || advisory_check_every_install`
///   → live OSV API (`run_transitive_osv_gate`)
/// - otherwise, when `advisory_check_on_install != Off`
///   → local mirror (`run_transitive_osv_gate_via_mirror`)
/// - otherwise → no OSV check
///
/// `advisory_check` is the caller's already-upgraded policy
/// (paranoid → `Required`). Both gates internally short-circuit
/// on `Off`, but skip the call entirely so an empty graph
/// doesn't get a useless `transitive_registry_pairs` walk.
///
/// Returns whether an OSV gate covered this install: see [`AdvisoryVerdict`].
/// The `defaultTrust` build-policy floor consults this: it only trusts a
/// listed package when the advisory machinery vouched for the graph,
/// so turning every advisory check off turns the floor off with it.
///
/// An `--offline` install runs what needs no network: see
/// [`advisory_check_offline`]. `cache_dir` holds the bloom and the mirror.
#[allow(clippy::too_many_arguments)]
pub async fn run_post_resolve_osv_routing(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    network_mode: aube_registry::NetworkMode,
    cache_dir: Option<&Path>,
    fresh_resolution: bool,
    osv_transitive_check: bool,
    advisory_check: AdvisoryCheck,
    advisory_check_on_install: AdvisoryCheckOnInstall,
    advisory_bloom_check: AdvisoryBloomCheck,
    advisory_check_every_install: bool,
) -> miette::Result<AdvisoryVerdict> {
    let offline = network_mode == aube_registry::NetworkMode::Offline;
    let needs_live_api = osv_transitive_check || advisory_check_every_install || fresh_resolution;
    if needs_live_api {
        if !matches!(advisory_check, AdvisoryCheck::Off) {
            if offline {
                return advisory_check_offline(
                    cwd,
                    graph,
                    cache_dir,
                    Offline::Live(advisory_check),
                );
            }
            run_transitive_osv_gate(cwd, graph, advisory_check).await?;
            return Ok(AdvisoryVerdict::Vetted);
        }
    } else if !matches!(advisory_bloom_check, AdvisoryBloomCheck::Off) {
        if offline {
            return advisory_check_offline(
                cwd,
                graph,
                cache_dir,
                Offline::Bloom(advisory_bloom_check),
            );
        }
        // Bloom preferred over the local-mirror fallback when both
        // are configured: it's <1 MB on the wire vs the mirror's
        // 200 MB zip, and bloom hits escalate to the same live-API
        // oracle the fresh-resolution path uses, so a confirmed
        // hit produces the identical `ERR_AUBE_MALICIOUS_PACKAGE`
        // either way.
        run_transitive_osv_gate_via_bloom(cwd, graph, cache_dir, advisory_bloom_check).await?;
        return Ok(AdvisoryVerdict::Vetted);
    } else if !matches!(advisory_check_on_install, AdvisoryCheckOnInstall::Off) {
        if offline {
            let policy = Offline::Mirror(advisory_check_on_install);
            return advisory_check_offline(cwd, graph, cache_dir, policy);
        }
        run_transitive_osv_gate_via_mirror(cwd, graph, cache_dir, advisory_check_on_install)
            .await?;
        return Ok(AdvisoryVerdict::Vetted);
    }
    Ok(AdvisoryVerdict::Unchecked)
}

/// What the post-resolve advisory routing established about an install's graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisoryVerdict {
    /// A gate checked it and found nothing, or it holds nothing to check.
    Vetted,
    /// The install runs no advisory check.
    Unchecked,
    /// A check the install runs could not, for want of the network: it is
    /// owed to the next install that can run it.
    Owed,
}

/// The advisory backend an `--offline` install was routed to, with its policy.
#[derive(Clone, Copy)]
enum Offline {
    Live(AdvisoryCheck),
    Bloom(AdvisoryBloomCheck),
    Mirror(AdvisoryCheckOnInstall),
}

/// The verdict of an `--offline` install's advisory check. A graph with nothing
/// to ask OSV about needs no network, and a mirror or bloom synced within its
/// refresh window answers from disk, as an online install would without a
/// refresh, except that a bloom hit needs the live API to confirm. Anything else
/// needs OSV: a policy that requires a verdict fails, as an unreachable OSV
/// does, and any other leaves the check owed, so the `defaultTrust` floor
/// defers what only vetting would allow to the next install that can vet it.
fn advisory_check_offline(
    cwd: &Path,
    graph: &aube_lockfile::LockfileGraph,
    cache_dir: Option<&Path>,
    backend: Offline,
) -> miette::Result<AdvisoryVerdict> {
    let pairs = transitive_registry_pairs(cwd, graph);
    if pairs.is_empty() {
        return Ok(AdvisoryVerdict::Vetted);
    }
    let (setting, required) = match backend {
        Offline::Live(policy) => ("advisoryCheck", matches!(policy, AdvisoryCheck::Required)),
        Offline::Bloom(policy) => (
            "advisoryBloomCheck",
            matches!(policy, AdvisoryBloomCheck::Required),
        ),
        Offline::Mirror(policy) => (
            "advisoryCheckOnInstall",
            matches!(policy, AdvisoryCheckOnInstall::Required),
        ),
    };
    match (backend, cache_dir) {
        (Offline::Mirror(_), Some(dir)) => {
            let mirror = OsvMirror::open(dir);
            if mirror.load_if_fresh(aube_registry::osv_mirror::DEFAULT_MAX_AGE)
                && let Ok(hits) = mirror.lookup_advisories_versioned(&pairs)
            {
                return mirror_verdict(&hits).map(|()| AdvisoryVerdict::Vetted);
            }
        }
        (Offline::Bloom(_), Some(dir)) => {
            let bloom = OsvBloomClient::open(dir);
            if bloom.load_if_fresh(aube_registry::osv_bloom_client::DEFAULT_MAX_AGE)
                && bloom
                    .probe_lockfile(&pairs)
                    .is_ok_and(|hits| hits.is_empty())
            {
                return Ok(AdvisoryVerdict::Vetted);
            }
        }
        _ => {}
    }
    if required {
        return Err(miette!(
            code = ERR_AUBE_ADVISORY_CHECK_FAILED,
            "an offline install cannot check OSV advisories and `{setting} = required` is set"
        ));
    }
    tracing::debug!("offline install; skipping the `{setting}` advisory check");
    Ok(AdvisoryVerdict::Owed)
}

/// What the mirror's hits say about an install.
fn mirror_verdict(hits: &[MaliciousAdvisory]) -> miette::Result<()> {
    if hits.is_empty() {
        return Ok(());
    }
    Err(miette!(
        code = ERR_AUBE_MALICIOUS_PACKAGE,
        "{}",
        format_malicious_message(
            "refusing to install malicious package(s):",
            hits,
            "Set `advisoryCheckOnInstall = off` to bypass (not recommended).",
        ),
    ))
}

/// Live-API transitive OSV `MAL-*` check.
///
/// Runs against the full post-resolve transitive set, batch-querying
/// `api.osv.dev`. Used by the fresh-resolution install paths —
/// `aube add`, `aube update`, missing-lockfile installs, and any
/// install where the resolver picked a `(name, version)` the
/// lockfile didn't already pin. The companion
/// [`run_transitive_osv_gate_via_mirror`] is the local-mirror
/// fallback for plain reinstalls where the lockfile was authoritative.
///
/// Policy mapping (same shape as the existing CLI-name gate):
/// - `Off` → no-op.
/// - `On` → OSV fetch failures degrade to
///   `WARN_AUBE_ADVISORY_CHECK_FAILED` and install proceeds.
/// - `Required` → fetch failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`.
pub async fn run_transitive_osv_gate(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    policy: AdvisoryCheck,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheck::Off) {
        return Ok(());
    }
    let pairs = transitive_registry_pairs(cwd, graph);
    if pairs.is_empty() {
        return Ok(());
    }
    let client = match aube_registry::supply_chain::build_probe_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "supply-chain probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "supply-chain probe client could not be initialised and `advisoryCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    osv_gate_versioned(
        &client,
        &pairs,
        policy,
        "refusing to install malicious package(s):",
    )
    .await
}

/// Mirror-backed transitive OSV `MAL-*` check for plain reinstalls.
///
/// Counterpart to [`run_transitive_osv_gate`]. Fires when none of
/// the fresh-resolution triggers apply (no `aube add` / `aube
/// update`, no `advisoryCheckEveryInstall`, no lockfile drift) — so
/// the live-API gate is dormant and the mirror picks up the slack
/// against the post-resolve graph without an `api.osv.dev`
/// round-trip on every reinstall. Off by default.
///
/// Policy mapping (mirrors the live-API gate's shape so CI configs
/// that have `advisoryCheck = required` can mirror that bit onto
/// `advisoryCheckOnInstall = required` without surprise):
/// - `Off` → no-op.
/// - `On` → mirror refresh failures degrade to `WARN_AUBE_OSV_MIRROR_REFRESH_FAILED`
///   and a `tracing::warn!`; install continues against the prior
///   (possibly empty) on-disk index.
/// - `Required` → mirror refresh failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`,
///   same as the live-API gate.
pub async fn run_transitive_osv_gate_via_mirror(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    cache_dir: Option<&Path>,
    policy: AdvisoryCheckOnInstall,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheckOnInstall::Off) {
        return Ok(());
    }
    let pairs = transitive_registry_pairs(cwd, graph);
    if pairs.is_empty() {
        return Ok(());
    }
    let Some(cache_dir) = cache_dir else {
        // `$HOME` (or platform equivalent) is unset, so we can't
        // open the mirror. Same policy split as a refresh failure
        // — `Required` is a hard stop, `On` is a warning.
        tracing::warn!(
            code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
            "OSV mirror cache dir unavailable (HOME/XDG_CACHE_HOME unset); skipping install-time advisory check"
        );
        if matches!(policy, AdvisoryCheckOnInstall::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV mirror cache dir unavailable and `advisoryCheckOnInstall = required` is set"
            ));
        }
        return Ok(());
    };
    let mirror = OsvMirror::open(cache_dir);
    let client = match OsvMirror::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
                "OSV mirror probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryCheckOnInstall::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV mirror probe client could not be initialised and `advisoryCheckOnInstall = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if let Err(e) = mirror.refresh_if_stale_default(&client).await {
        tracing::warn!(
            code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
            "OSV mirror refresh failed: {e}"
        );
        if matches!(policy, AdvisoryCheckOnInstall::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV mirror refresh failed and `advisoryCheckOnInstall = required` is set: {e}"
            ));
        }
        // Fall through under `On`: `refresh_if_stale` already
        // seeded the in-memory cache with whatever the on-disk
        // index held going in, so `lookup_advisories` below
        // checks against the previously cached data. When the
        // mirror has never been synced successfully the prior
        // data is empty and lookup is a no-op — the warning is
        // the only user-visible signal in that case.
    }
    let hits = match mirror.lookup_advisories_versioned(&pairs) {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_MIRROR_REFRESH_FAILED,
                "OSV mirror lookup failed: {e}"
            );
            if matches!(policy, AdvisoryCheckOnInstall::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV mirror lookup failed and `advisoryCheckOnInstall = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    mirror_verdict(&hits)
}

/// Bloom-prefilter transitive OSV `MAL-*` check for lockfile-driven
/// installs. Probes each `(registry_name, semver-major)` against the
/// upstream-published bloom (sub-MB, regenerated every 10 minutes
/// by `endevco/osv-bloom`); only bloom hits escalate to the live
/// OSV API for exact-version confirmation. Cheap enough on the wire
/// that a future PR can flip the default to `on` once we've watched
/// the FPR in real installs.
///
/// Policy mapping mirrors the live-API gate so settings can be
/// composed sensibly:
/// - `Off` → no-op.
/// - `On` → bloom refresh / live-API failures degrade to
///   `WARN_AUBE_OSV_BLOOM_REFRESH_FAILED` or
///   `WARN_AUBE_ADVISORY_CHECK_FAILED` and install proceeds.
/// - `Required` → refresh / live-API failures map to
///   `ERR_AUBE_ADVISORY_CHECK_FAILED`. Confirmed hits map to
///   `ERR_AUBE_MALICIOUS_PACKAGE` under both `On` and `Required`,
///   identical to every other OSV gate.
pub async fn run_transitive_osv_gate_via_bloom(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
    cache_dir: Option<&Path>,
    policy: AdvisoryBloomCheck,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryBloomCheck::Off) {
        return Ok(());
    }
    let pkgs = transitive_registry_pairs(cwd, graph);
    if pkgs.is_empty() {
        return Ok(());
    }
    let Some(cache_dir) = cache_dir else {
        tracing::warn!(
            code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
            "OSV bloom cache dir unavailable (HOME/XDG_CACHE_HOME unset); skipping bloom check"
        );
        if matches!(policy, AdvisoryBloomCheck::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV bloom cache dir unavailable and `advisoryBloomCheck = required` is set"
            ));
        }
        return Ok(());
    };
    let bloom_client = OsvBloomClient::open(cache_dir);
    let http = match OsvBloomClient::build_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
                "OSV bloom probe client init failed: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV bloom probe client could not be initialised and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if let Err(e) = bloom_client.refresh_if_stale_default(&http).await {
        tracing::warn!(
            code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
            "OSV bloom refresh failed: {e}"
        );
        if matches!(policy, AdvisoryBloomCheck::Required) {
            return Err(miette!(
                code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                "OSV bloom refresh failed and `advisoryBloomCheck = required` is set: {e}"
            ));
        }
        return Ok(());
    }
    let bloom_hits = match bloom_client.probe_lockfile(&pkgs) {
        Ok(hits) => hits,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_OSV_BLOOM_REFRESH_FAILED,
                "OSV bloom probe failed: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV bloom probe failed and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    if bloom_hits.is_empty() {
        return Ok(());
    }
    // Escalate to the live OSV API for exact-version confirmation.
    // The bloom is a prefilter: a hit is a *probable* malicious
    // package, not a confirmed one. False positives turn into one
    // extra `/querybatch` request per FP, which the existing
    // chunking in `fetch_malicious_advisories` already handles.
    let live_policy = match policy {
        AdvisoryBloomCheck::Required => AdvisoryCheck::Required,
        _ => AdvisoryCheck::On,
    };
    let live_client = match aube_registry::supply_chain::build_probe_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "live-OSV probe client init failed during bloom escalation: {e}"
            );
            if matches!(policy, AdvisoryBloomCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "live-OSV probe client could not be initialised and `advisoryBloomCheck = required` is set: {e}"
                ));
            }
            return Ok(());
        }
    };
    // Escalate through the versioned gate: the bloom probe returns
    // the `(name, version)` pairs that *might* be malicious; the
    // live API confirms or clears each pair against its exact
    // pinned version. Name-only escalation here would collapse a
    // version-specific compromise (e.g. `ansi-regex@6.2.1`) into a
    // permanent name-level block of every release. The bloom path's
    // `On`/`Required` policy is `advisoryBloomCheck`, not
    // `advisoryCheck` — `osv_gate_versioned_with_bypass` threads
    // that setting name through to the `ERR_AUBE_MALICIOUS_PACKAGE`
    // footer and the required-failure message.
    osv_gate_versioned_with_bypass(
        &live_client,
        &bloom_hits,
        live_policy,
        "refusing to install malicious package(s):",
        "advisoryBloomCheck",
    )
    .await
}

/// True when the resolved graph contains at least one
/// `(registry_name, version)` pair the pre-existing lockfile
/// didn't already pin — meaning the resolver did fresh work and
/// the result deserves a live-API OSV pass rather than the
/// mirror-backed fallback. A missing pre-existing lockfile
/// (`None`) is treated as drift by definition: nothing on disk
/// vouched for what just got resolved.
///
/// Filtered to public-npmjs registry names so private / workspace
/// / git / file deps don't get classified as "new" just because
/// they aren't in a public-npmjs comparison set.
pub fn lockfile_has_new_picks(
    cwd: &std::path::Path,
    prior: Option<&aube_lockfile::LockfileGraph>,
    resolved: &aube_lockfile::LockfileGraph,
) -> bool {
    use std::collections::HashSet;
    let npm_config = aube_registry::config::NpmConfig::load(cwd);
    // Both the prior-pairs set and the resolved walk filter by
    // `local_source.is_none()` + `is_public_npmjs`. Building the
    // prior set as empty when `prior` is `None` means a
    // workspace-only project (all `link:` / `file:` / workspace
    // deps, no public npm) doesn't get classified as drift just
    // because there's no lockfile — the resolved walk also drops
    // those entries, so no fresh pair survives and the function
    // returns `false`. Public-npmjs entries against `None` prior
    // are real fresh picks and surface correctly.
    let prior_pairs: HashSet<(&str, &str)> = prior
        .map(|g| {
            g.packages
                .values()
                .filter(|p| p.local_source.is_none())
                .map(|p| (p.registry_name(), p.version.as_str()))
                .collect()
        })
        .unwrap_or_default();
    resolved
        .packages
        .values()
        .filter(|p| p.local_source.is_none())
        .filter(|p| npm_config.is_public_npmjs(p.registry_name()))
        .any(|p| !prior_pairs.contains(&(p.registry_name(), p.version.as_str())))
}

/// Distinct public-npmjs `(registry_name, version)` pairs in
/// `graph`, filtered to match the CLI-name gate's
/// `registry_bound_inputs_for_supply_chain` shape so a scoped
/// registry override (`@myorg:registry=...`) or a swapped default
/// registry doesn't ship internal package names to OSV. Workspace /
/// `link:` / `file:` entries drop out via
/// `LockedPackage::local_source.is_none()`. Sorted + deduped so
/// aliased entries (`{"my-alias": "npm:lodash@^4"}`) collapse onto
/// their real registry name.
///
/// Pairs (not just names) because the post-resolve OSV check
/// needs to ask "is *this specific version* malicious?" — a
/// name-only query collapses version-specific compromises (e.g.
/// the Sep 2025 `ansi-regex@6.2.1` worm) into a permanent
/// name-level block of every published release.
fn transitive_registry_pairs(
    cwd: &std::path::Path,
    graph: &aube_lockfile::LockfileGraph,
) -> Vec<(String, String)> {
    let npm_config = aube_registry::config::NpmConfig::load(cwd);
    let mut pairs: Vec<(String, String)> = graph
        .packages
        .values()
        .filter(|pkg| pkg.local_source.is_none())
        .filter(|pkg| npm_config.is_public_npmjs(pkg.registry_name()))
        .map(|pkg| (pkg.registry_name().to_string(), pkg.version.clone()))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

/// Parse `allowedUnpopularPackages` entries into compiled
/// `glob::Pattern`s. Invalid entries are logged and dropped — we'd
/// rather miss an exemption (and prompt the user) than fail the
/// whole `aube add` over a typo in a user-defined glob.
fn compile_allowed_unpopular(raw: &[String]) -> Vec<glob::Pattern> {
    raw.iter()
        .filter_map(|p| match glob::Pattern::new(p) {
            Ok(pat) => Some(pat),
            Err(e) => {
                tracing::warn!("ignoring malformed allowedUnpopularPackages entry `{p}`: {e}");
                None
            }
        })
        .collect()
}

fn download_names_to_gate(names: &[String], allowed_unpopular_globs: &[String]) -> Vec<String> {
    let patterns = compile_allowed_unpopular(allowed_unpopular_globs);
    names
        .iter()
        .filter(|name| !patterns.iter().any(|pattern| pattern.matches(name)))
        .cloned()
        .collect()
}

async fn osv_gate_versioned(
    client: &reqwest::Client,
    pairs: &[(String, String)],
    policy: AdvisoryCheck,
    refusal_header: &str,
) -> miette::Result<()> {
    osv_gate_versioned_with_bypass(client, pairs, policy, refusal_header, "advisoryCheck").await
}

/// Versioned-OSV gate with an overridable bypass-setting name.
/// Used by the bloom-prefilter escalation path so the
/// `ERR_AUBE_MALICIOUS_PACKAGE` footer and
/// `ERR_AUBE_ADVISORY_CHECK_FAILED` message point the user at
/// `advisoryBloomCheck` — the setting that actually controls that
/// install gate — rather than `advisoryCheck`, which doesn't.
async fn osv_gate_versioned_with_bypass(
    client: &reqwest::Client,
    pairs: &[(String, String)],
    policy: AdvisoryCheck,
    refusal_header: &str,
    bypass_setting: &str,
) -> miette::Result<()> {
    if matches!(policy, AdvisoryCheck::Off) {
        return Ok(());
    }
    handle_osv_result(
        fetch_malicious_advisories_versioned(client, pairs).await,
        policy,
        refusal_header,
        bypass_setting,
    )
}

fn handle_osv_result(
    result: Result<Vec<MaliciousAdvisory>, aube_registry::supply_chain::SupplyChainError>,
    policy: AdvisoryCheck,
    refusal_header: &str,
    bypass_setting: &str,
) -> miette::Result<()> {
    match result {
        Ok(hits) if hits.is_empty() => Ok(()),
        Ok(hits) => Err(miette!(
            code = ERR_AUBE_MALICIOUS_PACKAGE,
            "{}",
            format_malicious_message(
                refusal_header,
                &hits,
                &format!("Set `{bypass_setting} = off` to bypass (not recommended)."),
            ),
        )),
        Err(e) => {
            tracing::warn!(
                code = WARN_AUBE_ADVISORY_CHECK_FAILED,
                "OSV advisory check failed: {e}"
            );
            // `AdvisoryCheck::Off` short-circuits at the top of the
            // caller and never reaches this branch — only the
            // `On` / `Required` split needs handling here.
            if matches!(policy, AdvisoryCheck::Required) {
                return Err(miette!(
                    code = ERR_AUBE_ADVISORY_CHECK_FAILED,
                    "OSV advisory check failed and `{bypass_setting} = required` is set: {e}"
                ));
            }
            Ok(())
        }
    }
}

/// Format the user-facing refusal message. Versioned hits surface
/// as `name@version (MAL-…)`; name-only hits (the pre-resolve `aube
/// add` gate) surface as `name (MAL-…)` since no version was
/// queried.
fn format_malicious_message(header: &str, hits: &[MaliciousAdvisory], footer: &str) -> String {
    let mut lines = vec![header.to_string()];
    for hit in hits {
        let display_name = match &hit.version {
            Some(v) => format!("{}@{}", hit.package, v),
            None => hit.package.clone(),
        };
        lines.push(format!(
            "  - {} ({}: {})",
            display_name,
            hit.advisory_id,
            advisory_url(&hit.advisory_id),
        ));
    }
    lines.push(String::new());
    lines.push(footer.to_string());
    lines.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageNameSuggestion {
    name: String,
    rank: usize,
    distance: u8,
}

async fn similar_name_gate(names: &[String], prompt: &LowDownloadPrompt) -> miette::Result<()> {
    // The gate reads ABSENCE from the corpus as "nobody installs this", which
    // only holds for the real 100,000-name list. Builds without it fall back to
    // the metadata-primer names — alphabetical, and 100 entries in dev or 2000 in
    // release — where absence means nothing and the reported "top-100,000
    // popularity rank #N" is an alphabetical position. Refusing an install on
    // that is worse than not checking.
    if !aube_resolver::popular_package_names_are_ranked() {
        return Ok(());
    }
    let corpus = aube_resolver::popular_package_names();
    for name in names {
        let Some(suggestion) = find_similar_package_name(name, corpus) else {
            continue;
        };
        tracing::warn!(
            code = WARN_AUBE_SIMILAR_PACKAGE_NAME,
            "{name} resembles {} (popularity rank #{}, edit distance {})",
            suggestion.name,
            suggestion.rank,
            suggestion.distance
        );
        if !confirm_similar_package(prompt, name, &suggestion).await? {
            return Err(miette!(
                code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
                "user aborted `{} {name}`",
                aube_util::cmd("add")
            ));
        }
    }
    Ok(())
}

/// Find the most plausible package the requested name is a typo OF.
///
/// A package among the 100,000 most-downloaded on npm is not a typosquat, so a
/// request that appears in the corpus at all is cleared outright rather than
/// compared against the rest of it.
///
/// The blunt form of that rule is what the precision requires. Comparing every
/// name against the whole corpus refuses essentially everything worth installing
/// and points users AT the squatter as it goes — `react` rejected in favour of
/// `preact`, `lodash` of `loadash`, `debug` of `dbug`. Restricting candidates to
/// names that OUTRANK the request fixes those but still refuses **847 of the top
/// 10,000** (measured): `ws` for `ms`, `qs` for `ms`, `micromatch` for
/// `picomatch`, `safer-buffer` for `safe-buffer` — all legitimate, and this gate
/// hard-fails a non-interactive install. Clearing corpus members outright takes
/// that to **0 of the top 10,000** while `raect`, `axois` and `expresss` are all
/// still caught, because a squat that nobody installs cannot rank.
///
/// What it gives up is a squat popular enough to be in the corpus itself
/// (`expres`, and `lodahs` since the December 2026 ranking). Those have real
/// download volume, which is the OSV advisory check's and the downloads floor's
/// territory rather than a spelling heuristic's: OSV lists every version of
/// `lodahs` as malicious, so an advisory hit still refuses it.
fn find_similar_package_name(name: &str, corpus: &str) -> Option<PackageNameSuggestion> {
    let mut best: Option<PackageNameSuggestion> = None;
    for (index, candidate) in corpus.lines().enumerate() {
        if name == candidate {
            return None;
        }
        let Some((requested_part, candidate_part)) = comparable_name_parts(name, candidate) else {
            continue;
        };
        let threshold = edit_limit(requested_part, candidate_part);
        let Some(distance) = bounded_damerau_levenshtein(requested_part, candidate_part, threshold)
        else {
            continue;
        };
        if !edits_fit_each_word(requested_part, candidate_part) {
            continue;
        }
        let suggestion = PackageNameSuggestion {
            name: candidate.to_string(),
            rank: index + 1,
            distance,
        };
        if best
            .as_ref()
            .is_none_or(|current| (distance, index) < (current.distance, current.rank - 1))
        {
            best = Some(suggestion);
        }
    }
    best
}

fn edit_limit(left: &str, right: &str) -> u8 {
    if left.len().max(right.len()) >= 5 {
        2
    } else {
        1
    }
}

/// A name is a run of words joined by `@`, `/`, `-`, `.` and `_`, and the edit
/// budget only makes sense against the word the edits land in. Measured over the
/// whole name, two edits in a twelve-character name look like a slip, but in
/// `@ui-sdk/core` and `@aa-sdk/core` they replace all of `ui`, and in
/// `eslint-plugin-pug` and `eslint-plugin-vue` all but one letter of `pug`. Those
/// name different things, not a misspelling of one thing.
///
/// So when both names have the same words in the same arrangement, each word
/// that differs must be within the limit for its own length. A name whose
/// separators differ (`crossenv` and `cross-env`) has no word-for-word
/// alignment and keeps the whole-name comparison alone. Measured against the
/// real corpus, names ranked 50,001 to 100,000 checked against the top 50,000
/// (every one a legitimate package) go from 131 of a 2,000-name sample flagged
/// to 101. Of a 50-name sample of published and hand-made typosquats, the only
/// one it stops flagging is `http-proxy.js`, which had matched `tcp-proxy.js`.
/// That is a spot check, not a recall guarantee.
fn edits_fit_each_word(requested: &str, candidate: &str) -> bool {
    let is_separator = |c: char| matches!(c, '@' | '/' | '-' | '.' | '_');
    if !requested
        .chars()
        .filter(|&c| is_separator(c))
        .eq(candidate.chars().filter(|&c| is_separator(c)))
    {
        return true;
    }
    requested
        .split(is_separator)
        .zip(candidate.split(is_separator))
        .all(|(left, right)| {
            left == right
                || bounded_damerau_levenshtein(left, right, edit_limit(left, right)).is_some()
        })
}

fn comparable_name_parts<'a>(requested: &'a str, candidate: &'a str) -> Option<(&'a str, &'a str)> {
    let requested_scoped = requested
        .strip_prefix('@')
        .and_then(|name| name.split_once('/'));
    let candidate_scoped = candidate
        .strip_prefix('@')
        .and_then(|name| name.split_once('/'));
    match (requested_scoped, candidate_scoped) {
        (None, None) => Some((requested, candidate)),
        (Some((requested_scope, _)), Some((candidate_scope, _)))
            if requested_scope != candidate_scope =>
        {
            Some((requested, candidate))
        }
        _ => None,
    }
}

/// Optimal-string-alignment distance with an upper bound. npm package
/// names are ASCII and capped at 214 characters, so fixed rows avoid
/// allocating while scanning the embedded popularity corpus.
fn bounded_damerau_levenshtein(left: &str, right: &str, limit: u8) -> Option<u8> {
    const MAX_NAME_LEN: usize = 214;
    if !left.is_ascii()
        || !right.is_ascii()
        || left.len() > MAX_NAME_LEN
        || right.len() > MAX_NAME_LEN
        || left.len().abs_diff(right.len()) > usize::from(limit)
    {
        return None;
    }
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut previous_previous = [0_u16; MAX_NAME_LEN + 1];
    let mut previous = [0_u16; MAX_NAME_LEN + 1];
    let mut current = [0_u16; MAX_NAME_LEN + 1];
    for (j, cell) in previous.iter_mut().take(right.len() + 1).enumerate() {
        *cell = j as u16;
    }
    for i in 1..=left.len() {
        current[0] = i as u16;
        let mut row_min = current[0];
        for j in 1..=right.len() {
            let substitution = previous[j - 1] + u16::from(left[i - 1] != right[j - 1]);
            current[j] = (previous[j] + 1).min(current[j - 1] + 1).min(substitution);
            if i > 1 && j > 1 && left[i - 1] == right[j - 2] && left[i - 2] == right[j - 1] {
                current[j] = current[j].min(previous_previous[j - 2] + 1);
            }
            row_min = row_min.min(current[j]);
        }
        if row_min > u16::from(limit) {
            return None;
        }
        previous_previous = previous;
        previous = current;
    }
    let distance = previous[right.len()];
    (distance <= u16::from(limit)).then_some(distance as u8)
}

fn similar_name_refusal(name: &str, suggestion: &PackageNameSuggestion) -> miette::Report {
    miette!(
        code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
        "refusing to add {name}: did you mean {} (top-100,000 rank #{}, edit distance {})? After verifying the package name, pass --allow-similar-name, or add it to `allowedUnpopularPackages` in .npmrc to keep it allowed.",
        suggestion.name,
        suggestion.rank,
        suggestion.distance
    )
}

async fn confirm_similar_package(
    prompt: &LowDownloadPrompt,
    name: &str,
    suggestion: &PackageNameSuggestion,
) -> miette::Result<bool> {
    let refusal = || similar_name_refusal(name, suggestion);
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_similar_package(name, suggestion)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => control
            .confirm(
                crate::commands::install::InstallPrompt::SimilarPackageName {
                    package: name.to_string(),
                    suggested_package: suggestion.name.clone(),
                    popularity_rank: suggestion.rank,
                    edit_distance: suggestion.distance,
                },
            )
            .await
            .unwrap_or_else(|| Err(refusal())),
    }
}

fn prompt_similar_package(name: &str, suggestion: &PackageNameSuggestion) -> miette::Result<bool> {
    let mut stderr = nub_output::stderr().lock();
    writeln!(stderr, "  ⚠ {name} resembles a popular package:").ok();
    writeln!(
        stderr,
        "    • did you mean {}? (top-100,000 rank #{}, edit distance {})",
        suggestion.name, suggestion.rank, suggestion.distance
    )
    .ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_SIMILAR_PACKAGE_NAME,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

async fn downloads_gate(
    client: &reqwest::Client,
    names: &[String],
    threshold: u64,
    prompt: &LowDownloadPrompt,
) -> miette::Result<()> {
    let mut set: tokio::task::JoinSet<(String, Result<DownloadCount, _>)> =
        tokio::task::JoinSet::new();
    for name in names {
        let client = client.clone();
        let name = name.clone();
        set.spawn(async move {
            let result = fetch_weekly_downloads_with(&client, &name).await;
            (name, result)
        });
    }
    // Preserve input order so the warning / prompt sequence is
    // deterministic regardless of which probe returns first.
    let mut by_name: std::collections::HashMap<String, _> =
        std::collections::HashMap::with_capacity(names.len());
    while let Some(joined) = set.join_next().await {
        // `join_next` only errors on panic / cancellation — those are
        // bugs in this call site rather than expected probe failures,
        // so propagate via tracing and skip the slot. The OSV gate
        // above is still the harder line.
        let (name, result) = match joined {
            Ok(pair) => pair,
            Err(e) => {
                tracing::debug!("downloads probe task join failed: {e}");
                continue;
            }
        };
        by_name.insert(name, result);
    }
    for name in names {
        let Some(result) = by_name.remove(name) else {
            continue;
        };
        let count = match result {
            Ok(c) => c,
            Err(e) => {
                // Treat a downloads-API fetch error as "no signal" —
                // we'd rather let a sketchy install through than break
                // every add when api.npmjs.org has a hiccup.
                tracing::debug!("downloads probe failed for {name}: {e}");
                continue;
            }
        };
        let DownloadCount::Known(weekly) = count else {
            // Scoped packages, brand-new names with no published
            // history, or registry mirrors that don't proxy
            // `api.npmjs.org` all fall here. No signal → no gate.
            continue;
        };
        if weekly >= threshold {
            continue;
        }
        tracing::warn!(
            code = WARN_AUBE_LOW_DOWNLOAD_PACKAGE,
            "{name}: {weekly} weekly downloads (threshold: {threshold})"
        );
        if !confirm_low_download(prompt, name, weekly, threshold).await? {
            return Err(miette!(
                code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
                "user aborted `{} {name}`",
                aube_util::cmd("add")
            ));
        }
    }
    Ok(())
}

fn low_download_refusal(name: &str, weekly: u64, threshold: u64) -> miette::Report {
    miette!(
        code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
        "refusing to add {name}: only {weekly} weekly downloads (threshold: {threshold}). After verifying the package, pass --allow-low-downloads, or add it to `allowedUnpopularPackages` in .npmrc to keep it allowed. `lowDownloadThreshold = 0` turns this check off."
    )
}

async fn confirm_low_download(
    prompt: &LowDownloadPrompt,
    name: &str,
    weekly: u64,
    threshold: u64,
) -> miette::Result<bool> {
    let refusal = || low_download_refusal(name, weekly, threshold);
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_continue(name, weekly, threshold)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => control
            .confirm(
                crate::commands::install::InstallPrompt::LowDownloadPackage {
                    package: name.to_string(),
                    weekly_downloads: weekly,
                    threshold,
                },
            )
            .await
            .unwrap_or_else(|| Err(refusal())),
    }
}

fn prompt_continue(name: &str, weekly: u64, threshold: u64) -> miette::Result<bool> {
    let mut stderr = nub_output::stderr().lock();
    writeln!(stderr, "  ⚠ {name} looks suspicious:").ok();
    writeln!(
        stderr,
        "    • {weekly} downloads last week (threshold: {threshold})"
    )
    .ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

fn new_name_refusal(name: &str, created: &str, minimum_age_minutes: u64) -> miette::Report {
    miette!(
        code = ERR_AUBE_NEW_PACKAGE_NAME,
        "refusing to add {name}: the package name was first published at {created}, within the configured `minimumPackageAge` of {minimum_age_minutes} minutes. After verifying the package, pass --allow-new-name, or add it to `allowedUnpopularPackages` in .npmrc to keep it allowed."
    )
}

async fn confirm_new_package(
    prompt: &LowDownloadPrompt,
    name: &str,
    created: &str,
    minimum_age_minutes: u64,
) -> miette::Result<bool> {
    let refusal = || new_name_refusal(name, created, minimum_age_minutes);
    match prompt {
        LowDownloadPrompt::Terminal
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() =>
        {
            prompt_new_package(name, created, minimum_age_minutes)
        }
        LowDownloadPrompt::Terminal => Err(refusal()),
        LowDownloadPrompt::Host(control) => control
            .confirm(crate::commands::install::InstallPrompt::NewPackageName {
                package: name.to_string(),
                created_at: created.to_string(),
                minimum_age_minutes,
            })
            .await
            .unwrap_or_else(|| Err(refusal())),
    }
}

fn prompt_new_package(name: &str, created: &str, minimum_age_minutes: u64) -> miette::Result<bool> {
    let mut stderr = nub_output::stderr().lock();
    writeln!(stderr, "  ⚠ {name} is a newly registered package name:").ok();
    writeln!(stderr, "    • first published {created}").ok();
    writeln!(stderr, "    • minimum age: {minimum_age_minutes} minutes").ok();
    write!(stderr, "  Continue adding {name}? [y/N] ").ok();
    stderr.flush().ok();
    drop(stderr);

    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).map_err(|e| {
        miette!(
            code = ERR_AUBE_NEW_PACKAGE_NAME,
            "failed to read confirmation: {e}"
        )
    })?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::install::{
        InstallControl, InstallPrompt, InstallPromptFuture, InstallPromptHandler,
    };
    use std::sync::{Arc, Mutex};

    struct RecordingPromptHandler {
        answer: bool,
        prompts: Mutex<Vec<InstallPrompt>>,
    }

    impl InstallPromptHandler for RecordingPromptHandler {
        fn confirm(&self, prompt: InstallPrompt) -> InstallPromptFuture<'_> {
            self.prompts.lock().unwrap().push(prompt);
            Box::pin(async move { Ok(self.answer) })
        }
    }

    #[tokio::test]
    async fn osv_gate_versioned_off_skips_network() {
        // `Off` short-circuits before any HTTP — important so users
        // who set `advisoryCheck = off` for an air-gapped registry
        // don't see spurious timeouts on add. The dummy client is
        // never touched on this code path; we still have to
        // construct one to satisfy the type signature.
        let client = aube_registry::supply_chain::build_probe_client()
            .expect("probe client builder shouldn't fail in tests");
        let pairs = vec![("lodash".to_string(), "4.17.21".to_string())];
        assert!(
            osv_gate_versioned(&client, &pairs, AdvisoryCheck::Off, "refusing to add:")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_gates_no_op_on_empty() {
        // Workspace/git/local-only invocations end up with an empty
        // registry-name list. The function must be a no-op in that
        // case (no network, no error) so those code paths stay free.
        assert!(
            run_gates(
                &[],
                &[],
                AdvisoryCheck::Required,
                1000,
                ReputationPolicy {
                    overrides: ReputationOverrides::default(),
                    prompt: LowDownloadPrompt::Terminal,
                    minimum_package_age_minutes: 43_200,
                    registry_client: &crate::commands::make_client(std::path::Path::new(".")),
                    packument_cache: std::path::Path::new("."),
                    full_packument_cache: std::path::Path::new("."),
                },
                &[],
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn run_gates_reports_a_missing_package_before_reputation_checks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".npmrc"),
            format!("registry={registry}\n"),
        )
        .unwrap();
        let client = crate::commands::make_client(project.path());
        let packument_cache = project.path().join("corgi");
        let full_packument_cache = project.path().join("full");

        let error = run_gates(
            &[],
            &["missing-package".to_string()],
            AdvisoryCheck::Off,
            0,
            ReputationPolicy {
                overrides: ReputationOverrides::default(),
                prompt: LowDownloadPrompt::Terminal,
                minimum_package_age_minutes: 0,
                registry_client: &client,
                packument_cache: &packument_cache,
                full_packument_cache: &full_packument_cache,
            },
            &[],
        )
        .await
        .unwrap_err();
        server.await.unwrap();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_NOT_FOUND)
        );
        assert_eq!(error.to_string(), "package not found: missing-package");
    }

    #[tokio::test]
    async fn metadata_gate_fetches_abbreviated_packuments_concurrently() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Neither response is written until both requests arrive. A
            // sequential metadata gate therefore cannot complete this server.
            let (first, _) = listener.accept().await.unwrap();
            let (second, _) = listener.accept().await.unwrap();
            let mut streams = [first, second];
            for stream in &mut streams {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request).await.unwrap();
            }
            let body = r#"{"name":"fixture","dist-tags":{},"versions":{}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            for stream in &mut streams {
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".npmrc"),
            format!("registry={registry}\n"),
        )
        .unwrap();
        let client = crate::commands::make_client(project.path());

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            package_metadata_gate(
                &client,
                &project.path().join("corgi"),
                &project.path().join("full"),
                &["first-package".to_string(), "second-package".to_string()],
                false,
            ),
        )
        .await;
        let package_created = match result {
            Ok(result) => result.unwrap(),
            Err(_) => {
                server.abort();
                panic!("metadata requests were serialized")
            }
        };
        server.await.unwrap();

        assert!(package_created.is_empty());
    }

    #[tokio::test]
    async fn package_metadata_gate_defers_the_age_policy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            let body = serde_json::json!({
                "name": "future-package",
                "dist-tags": { "latest": "1.0.0" },
                "versions": {
                    "1.0.0": { "name": "future-package", "version": "1.0.0" }
                },
                "time": {
                    "created": "9999-01-01T00:00:00.000Z",
                    "modified": "9999-01-01T00:00:00.000Z",
                    "1.0.0": "9999-01-01T00:00:00.000Z"
                }
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join(".npmrc"),
            format!("registry={registry}\n"),
        )
        .unwrap();
        let client = crate::commands::make_client(project.path());
        let packument_cache = project.path().join("corgi");
        let full_packument_cache = project.path().join("full");

        let package_created = package_metadata_gate(
            &client,
            &packument_cache,
            &full_packument_cache,
            &["future-package".to_string()],
            true,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(
            package_created,
            vec![(
                "future-package".to_string(),
                "9999-01-01T00:00:00.000Z".to_string()
            )]
        );

        let offline = client.with_network_mode(aube_registry::NetworkMode::Offline);
        let from_cache = package_metadata_gate(
            &offline,
            &packument_cache,
            &full_packument_cache,
            &["not-cached".to_string(), "future-package".to_string()],
            true,
        )
        .await
        .unwrap();
        assert_eq!(from_cache, package_created);
    }

    #[tokio::test]
    async fn embedded_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));

        assert!(
            confirm_low_download(&prompt, "@scope/tiny", 12, 1000)
                .await
                .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::LowDownloadPackage {
                package: "@scope/tiny".to_string(),
                weekly_downloads: 12,
                threshold: 1000,
            }]
        );
    }

    #[tokio::test]
    async fn embedded_confirmation_without_a_handler_fails_closed() {
        let prompt = LowDownloadPrompt::Host(InstallControl::silent());

        let error = confirm_low_download(&prompt, "tiny", 12, 1000)
            .await
            .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_LOW_DOWNLOAD_PACKAGE)
        );
    }

    #[tokio::test]
    async fn embedded_new_package_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));

        assert!(
            confirm_new_package(
                &prompt,
                "plausible-ai-package",
                "2026-07-28T10:00:00.000Z",
                1440,
            )
            .await
            .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::NewPackageName {
                package: "plausible-ai-package".to_string(),
                created_at: "2026-07-28T10:00:00.000Z".to_string(),
                minimum_age_minutes: 1440,
            }]
        );
    }

    #[tokio::test]
    async fn new_package_refusal_names_the_governing_setting() {
        let prompt = LowDownloadPrompt::Host(InstallControl::silent());
        let error = confirm_new_package(
            &prompt,
            "plausible-ai-package",
            "2026-07-28T10:00:00.000Z",
            43_200,
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("`minimumPackageAge`"));
        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_NEW_PACKAGE_NAME)
        );
    }

    #[tokio::test]
    async fn embedded_similar_name_confirmation_is_routed_to_the_host() {
        let handler = Arc::new(RecordingPromptHandler {
            answer: true,
            prompts: Mutex::new(Vec::new()),
        });
        let prompt =
            LowDownloadPrompt::Host(InstallControl::silent().with_prompt_handler(handler.clone()));
        let suggestion = PackageNameSuggestion {
            name: "lodash".to_string(),
            rank: 12,
            distance: 1,
        };

        assert!(
            confirm_similar_package(&prompt, "lodahs", &suggestion)
                .await
                .unwrap()
        );
        assert_eq!(
            *handler.prompts.lock().unwrap(),
            vec![InstallPrompt::SimilarPackageName {
                package: "lodahs".to_string(),
                suggested_package: "lodash".to_string(),
                popularity_rank: 12,
                edit_distance: 1,
            }]
        );
    }

    #[test]
    fn similar_name_detects_adjacent_transposition() {
        assert_eq!(
            find_similar_package_name("lodahs", "react\nlodash\nexpress\n"),
            Some(PackageNameSuggestion {
                name: "lodash".to_string(),
                rank: 2,
                distance: 1,
            })
        );
    }

    #[test]
    fn bundled_corpus_detects_common_package_typo() {
        // The corpus is live download data, and a squat that ranks into it is a
        // package by design (`lodahs` did, at #95918). Take a misspelling the
        // corpus doesn't hold, so this checks the embedded data rather than
        // which squats are popular this week.
        let corpus = aube_resolver::popular_package_names();
        let held = |name: &str| corpus.lines().any(|n| n == name);
        assert!(
            held("lodash"),
            "lodash should be present in the popularity corpus"
        );
        let typo = ["lodahs", "oldash", "lodasj", "lodashh"]
            .into_iter()
            .find(|typo| !held(typo))
            .expect("one misspelling of lodash should be absent from the corpus");
        let suggestion = find_similar_package_name(typo, corpus)
            .unwrap_or_else(|| panic!("{typo} should be caught as a misspelling of lodash"));
        assert_eq!(suggestion.name, "lodash");
        assert_eq!(suggestion.distance, 1);
    }

    #[test]
    fn similar_name_does_not_compare_packages_within_an_owned_scope() {
        assert_eq!(
            find_similar_package_name("@types/nub", "@types/nib\n@types/node\n"),
            None
        );
        assert_eq!(
            find_similar_package_name("@babel/parserr", "@babel/parser\n"),
            None
        );
    }

    #[test]
    fn similar_name_compares_full_name_across_scopes() {
        assert_eq!(
            find_similar_package_name("@type/node", "@types/node\n"),
            Some(PackageNameSuggestion {
                name: "@types/node".to_string(),
                rank: 1,
                distance: 1,
            })
        );
    }

    // Two edits that rewrite a whole short word name a different package, however
    // long the rest of the name is. A slip inside a word is still caught.
    #[test]
    fn similar_name_ignores_a_rewritten_word() {
        assert_eq!(
            find_similar_package_name("@ui-sdk/core", "@aa-sdk/core\n"),
            None
        );
        assert_eq!(
            find_similar_package_name("eslint-plugin-pug", "eslint-plugin-vue\n"),
            None
        );
        assert_eq!(
            find_similar_package_name("@ab-sdk/coer", "@aa-sdk/core\n"),
            Some(PackageNameSuggestion {
                name: "@aa-sdk/core".to_string(),
                rank: 1,
                distance: 2,
            })
        );
        assert_eq!(
            find_similar_package_name("crossenv", "cross-env\n"),
            Some(PackageNameSuggestion {
                name: "cross-env".to_string(),
                rank: 1,
                distance: 1,
            })
        );
    }

    #[test]
    fn similar_name_does_not_compare_scoped_with_unscoped() {
        assert_eq!(find_similar_package_name("@example/react", "react\n"), None);
    }

    #[test]
    fn similar_name_skips_exact_and_distant_names() {
        assert_eq!(
            find_similar_package_name("lodash", "lodash\nexpress\n"),
            None
        );
    }

    #[test]
    fn popular_package_is_not_flagged_by_a_lower_ranked_similar_name() {
        assert_eq!(
            find_similar_package_name("esbuild", "esbuild\nmsbuild\n"),
            None
        );
        assert_eq!(
            find_similar_package_name("@types/node", "@types/node\n@types/code\n"),
            None
        );
    }

    #[test]
    fn similar_name_prefers_distance_then_popularity_rank() {
        assert_eq!(
            find_similar_package_name("foobarz", "foobars\nfoobaz\n"),
            Some(PackageNameSuggestion {
                name: "foobars".to_string(),
                rank: 1,
                distance: 1,
            })
        );
    }

    // A request that is itself in the corpus is a package hundreds of thousands
    // of people install on purpose, whichever lookalikes surround it. Clearing it
    // outright is what takes the false-positive count across the top 10,000 from
    // 847 to 0 — `ms` sits one edit from both `ws` and `qs`, and all three ship.
    #[test]
    fn similar_name_clears_any_request_the_corpus_lists() {
        assert_eq!(find_similar_package_name("ms", "ws\nqs\nms\n"), None);
        assert_eq!(find_similar_package_name("qs", "ms\nws\nqs\n"), None);
    }

    // The exemption is decided by the whole corpus, not by the part scanned
    // before the match — a lookalike appearing EARLIER must not win the race and
    // refuse a request that the corpus goes on to list.
    #[test]
    fn similar_name_clears_a_listed_request_found_after_its_lookalike() {
        assert_eq!(
            find_similar_package_name("picomatch", "micromatch\npicomatch\n"),
            None
        );
    }

    // The case the gate exists for: a name the corpus does not list at all, one
    // edit from a name it does.
    #[test]
    fn similar_name_flags_a_request_the_corpus_does_not_list() {
        assert_eq!(
            find_similar_package_name("expresss", "react\nlodash\nexpress\n"),
            Some(PackageNameSuggestion {
                name: "express".to_string(),
                rank: 3,
                distance: 1,
            })
        );
    }

    /// Each refusal has to name the flag that clears that gate and the setting
    /// that clears it for good; a flag named for another gate is how a user gets
    /// sent looking at the wrong check.
    #[test]
    fn each_refusal_names_its_own_flag_and_the_durable_setting() {
        let suggestion = PackageNameSuggestion {
            name: "regl".to_string(),
            rank: 11387,
            distance: 2,
        };
        for (refusal, code, flag) in [
            (
                similar_name_refusal("reylo", &suggestion),
                ERR_AUBE_SIMILAR_PACKAGE_NAME,
                "--allow-similar-name",
            ),
            (
                new_name_refusal("reylo", "2026-11-01T00:00:00.000Z", 43_200),
                ERR_AUBE_NEW_PACKAGE_NAME,
                "--allow-new-name",
            ),
            (
                low_download_refusal("reylo", 3, 1000),
                ERR_AUBE_LOW_DOWNLOAD_PACKAGE,
                "--allow-low-downloads",
            ),
        ] {
            let message = refusal.to_string();
            assert_eq!(refusal.code().map(|c| c.to_string()).as_deref(), Some(code));
            assert!(message.contains(flag), "{code} must name {flag}: {message}");
            assert!(
                message.contains("`allowedUnpopularPackages` in .npmrc"),
                "{code} must name the durable setting: {message}"
            );
            for other in [
                "--allow-similar-name",
                "--allow-new-name",
                "--allow-low-downloads",
            ] {
                assert!(
                    other == flag || !message.contains(other),
                    "{code} must not point at {other}: {message}"
                );
            }
        }
    }

    #[test]
    fn exact_allowed_names_skip_reputation_gates() {
        let names = vec!["locked[tiny]".to_string(), "new-tiny".to_string()];
        let allowed = vec![glob::Pattern::escape("locked[tiny]")];

        assert_eq!(
            download_names_to_gate(&names, &allowed),
            vec!["new-tiny".to_string()]
        );
    }

    #[test]
    fn package_name_age_is_strictly_newer_than_cutoff() {
        let cutoff = "2026-07-27T00:00:00.000Z";
        assert!(is_new_package_name("2026-07-27T00:00:00.001Z", cutoff));
        assert!(!is_new_package_name(cutoff, cutoff));
        assert!(!is_new_package_name("2026-07-26T23:59:59.999Z", cutoff));
    }

    #[test]
    fn package_age_probe_requires_a_creation_timestamp() {
        let error = verified_package_created(
            "missing-time",
            Ok(aube_registry::Packument {
                name: "missing-time".to_string(),
                modified: None,
                versions: Default::default(),
                dist_tags: Default::default(),
                time: Default::default(),
            }),
        )
        .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_AGE_CHECK_FAILED)
        );
    }

    #[test]
    fn package_age_probe_reads_created_from_standard_packument() {
        let created = "2026-07-28T10:00:00.000Z";
        let value = verified_package_created(
            "plausible-ai-package",
            Ok(aube_registry::Packument {
                name: "plausible-ai-package".to_string(),
                modified: None,
                versions: Default::default(),
                dist_tags: Default::default(),
                time: [("created".to_string(), created.to_string())]
                    .into_iter()
                    .collect(),
            }),
        )
        .unwrap();

        assert_eq!(value, created);
    }

    #[test]
    fn package_age_probe_preserves_package_not_found() {
        let error = verified_package_created(
            "unreachable",
            Err(aube_registry::Error::NotFound("unreachable".to_string())),
        )
        .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_NOT_FOUND)
        );
        assert_eq!(error.to_string(), "package not found: unreachable");
    }

    #[test]
    fn package_age_probe_fails_closed_on_other_registry_errors() {
        let error = verified_package_created(
            "unreachable",
            Err(aube_registry::Error::Offline(
                "packument for unreachable".to_string(),
            )),
        )
        .unwrap_err();

        assert_eq!(
            error.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_AGE_CHECK_FAILED)
        );
        assert!(
            error
                .to_string()
                .contains("could not verify the package-name age for unreachable")
        );
    }

    #[test]
    fn missing_package_error_keeps_only_namespace_safe_suggestions() {
        let typo = package_not_found_error_with_corpus(
            "lodashh".to_string(),
            Some("react\nlodash\nexpress\n"),
        );
        assert_eq!(
            typo.code().map(|code| code.to_string()).as_deref(),
            Some(ERR_AUBE_PACKAGE_NOT_FOUND)
        );
        assert_eq!(
            typo.to_string(),
            "package not found: lodashh; did you mean lodash?"
        );

        let owned_scope = package_not_found_error_with_corpus(
            "@types/nub".to_string(),
            Some("@types/nib\n@types/node\n"),
        );
        assert_eq!(owned_scope.to_string(), "package not found: @types/nub");
    }

    #[test]
    fn compile_allowed_unpopular_drops_invalid_patterns() {
        // `[` is a malformed range — we keep the well-formed entries
        // and drop the broken one so a single typo doesn't disable
        // every exemption.
        let pats = compile_allowed_unpopular(&[
            "@myorg/*".to_string(),
            "[unterminated".to_string(),
            "internal-*".to_string(),
        ]);
        assert_eq!(pats.len(), 2);
        assert!(pats.iter().any(|p| p.matches("@myorg/foo")));
        assert!(pats.iter().any(|p| p.matches("internal-thing")));
        assert!(!pats.iter().any(|p| p.matches("public-pkg")));
    }

    #[test]
    fn compile_allowed_unpopular_scope_glob_matches_only_in_scope() {
        // `@myorg/*` should match every name in the `@myorg` scope
        // but not a same-named unscoped package, and not a different
        // scope. Catches the regression where a too-greedy pattern
        // (e.g. plain `myorg*`) would skip arbitrary names.
        let pats = compile_allowed_unpopular(&["@myorg/*".to_string()]);
        assert!(pats[0].matches("@myorg/utils"));
        assert!(pats[0].matches("@myorg/nested-name"));
        assert!(!pats[0].matches("@otherorg/utils"));
        assert!(!pats[0].matches("myorg-utils"));
    }

    fn registry_pkg(name: &str, version: &str) -> aube_lockfile::LockedPackage {
        aube_lockfile::LockedPackage {
            name: name.to_string(),
            version: version.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn transitive_registry_pairs_skips_local_source_entries() {
        // `file:` / `link:` / workspace edges resolve outside the
        // public registry — OSV has nothing to say about them, and
        // forwarding the workspace package name to OSV could leak
        // an internal name to a public API.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(pairs, vec![("lodash".to_string(), "4.17.21".to_string())],);
    }

    #[test]
    fn transitive_registry_pairs_dedups_by_registry_name_and_version() {
        // Alias entries (`{"my-alias": "npm:lodash@^4"}`) and the
        // real package both report under `registry_name() = "lodash"`.
        // The mirror lookup shouldn't see duplicates — and shouldn't
        // surface the alias name to the public API either.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let mut aliased = registry_pkg("my-alias", "4.17.21");
        aliased.alias_of = Some("lodash".to_string());
        packages.insert("my-alias@4.17.21".to_string(), aliased);
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(pairs, vec![("lodash".to_string(), "4.17.21".to_string())],);
    }

    #[test]
    fn transitive_registry_pairs_keeps_distinct_versions_of_one_name() {
        // Two pinned versions of the same name (common when a peer
        // pulls in an older copy) must both reach OSV — checking
        // only one would leave the other's per-version compromise
        // status unanswered.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "ansi-regex@3.0.1".to_string(),
            registry_pkg("ansi-regex", "3.0.1"),
        );
        packages.insert(
            "ansi-regex@6.2.1".to_string(),
            registry_pkg("ansi-regex", "6.2.1"),
        );
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let pairs = transitive_registry_pairs(tmp.path(), &graph);
        assert_eq!(
            pairs,
            vec![
                ("ansi-regex".to_string(), "3.0.1".to_string()),
                ("ansi-regex".to_string(), "6.2.1".to_string()),
            ],
        );
    }

    #[test]
    fn format_malicious_message_includes_version_when_present() {
        // Versioned hits should surface as `name@version` so the
        // user can see which pinned version OSV flagged. The
        // pre-resolve gate (no version) keeps the bare name shape
        // it had before.
        let hits = vec![
            MaliciousAdvisory {
                package: "ansi-regex".to_string(),
                advisory_id: "MAL-2025-46966".to_string(),
                version: Some("6.2.1".to_string()),
            },
            MaliciousAdvisory {
                package: "evil".to_string(),
                advisory_id: "MAL-9999".to_string(),
                version: None,
            },
        ];
        let msg = format_malicious_message("header:", &hits, "footer.");
        assert!(msg.contains("ansi-regex@6.2.1"));
        assert!(msg.contains("MAL-2025-46966"));
        assert!(msg.contains("- evil ("), "name-only hit keeps bare name");
        assert!(msg.starts_with("header:"));
        assert!(msg.ends_with("footer."));
    }

    #[test]
    fn add_exact_pin_refusal_uses_add_header() {
        let err = handle_osv_result(
            Ok(vec![MaliciousAdvisory {
                package: "nx".to_string(),
                advisory_id: "MAL-2025-41443".to_string(),
                version: Some("20.9.0".to_string()),
            }]),
            AdvisoryCheck::On,
            "refusing to add malicious package(s):",
            "advisoryCheck",
        )
        .expect_err("malicious hit should fail");
        let rendered = err.to_string();
        assert!(rendered.contains("refusing to add malicious package(s):"));
        assert!(!rendered.contains("refusing to install malicious package(s):"));
        assert!(rendered.contains("nx@20.9.0"));
    }

    #[test]
    fn lockfile_drift_no_prior_lockfile_is_drift_when_resolved_has_entries() {
        // No on-disk lockfile + non-empty resolve = fresh
        // resolution by definition. The router needs this to flip
        // to the live API even though the user typed plain
        // `aube install`.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let resolved = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_no_prior_with_only_workspace_entries_is_not_drift() {
        // Workspace-only project (all `link:` / `file:` / workspace
        // deps, no public npm) with no lockfile must NOT be classified
        // as fresh-resolution drift — the live-API OSV gate has
        // nothing to check against a graph of internal-only entries.
        // Regression: the `None`-prior short-circuit used to ignore
        // the local-source / public-npmjs filter and surfaced workspace
        // graphs as drift, forcing an unnecessary live-API hit.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let resolved = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_empty_resolve_and_no_prior_is_not_drift() {
        // No lockfile + nothing resolved (e.g. a workspace with no
        // deps) shouldn't flip the live-API gate on — there's
        // nothing to check anyway.
        let resolved = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), None, &resolved));
    }

    #[test]
    fn lockfile_drift_fully_pinned_is_not_drift() {
        // Prior and resolved hold the same (registry_name, version)
        // pair: the lockfile was authoritative, fall through to the
        // mirror path.
        use std::collections::BTreeMap;
        let mut prior_packages = BTreeMap::new();
        prior_packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let prior = aube_lockfile::LockfileGraph {
            packages: prior_packages.clone(),
            ..Default::default()
        };
        let resolved = aube_lockfile::LockfileGraph {
            packages: prior_packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[test]
    fn lockfile_drift_new_version_is_drift() {
        // Resolver picked a version the lockfile didn't pin — the
        // canonical fresh-resolution signal. Same name, different
        // version, both public-npmjs.
        use std::collections::BTreeMap;
        let mut prior_packages = BTreeMap::new();
        prior_packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let prior = aube_lockfile::LockfileGraph {
            packages: prior_packages,
            ..Default::default()
        };
        let mut resolved_packages = BTreeMap::new();
        resolved_packages.insert(
            "lodash@4.17.22".to_string(),
            registry_pkg("lodash", "4.17.22"),
        );
        let resolved = aube_lockfile::LockfileGraph {
            packages: resolved_packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[test]
    fn lockfile_drift_ignores_local_source_entries() {
        // Workspace / link: / file: entries shouldn't trigger
        // drift detection even when they aren't in the prior
        // lockfile — they don't resolve through the public
        // registry, so OSV has no signal on them.
        use std::collections::BTreeMap;
        let mut resolved_packages = BTreeMap::new();
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        resolved_packages.insert("@workspace/util@1.0.0".to_string(), linked);
        let resolved = aube_lockfile::LockfileGraph {
            packages: resolved_packages,
            ..Default::default()
        };
        let prior = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(!lockfile_has_new_picks(tmp.path(), Some(&prior), &resolved));
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_off_skips_network() {
        // Mirror of the live-API gate's off-policy test: `Off`
        // must short-circuit before any client construction or
        // network access.
        let graph = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate(tmp.path(), &graph, AdvisoryCheck::Off)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_via_mirror_off_short_circuits() {
        // `advisoryCheckOnInstall = off` is the default for every
        // user that hasn't opted in. A `LockfileGraph` with real
        // entries must not refresh the on-disk mirror or hit the
        // network — that would defeat the "no per-install network
        // cost" promise of the install-time gate.
        use std::collections::BTreeMap;
        let mut packages = BTreeMap::new();
        packages.insert(
            "lodash@4.17.21".to_string(),
            registry_pkg("lodash", "4.17.21"),
        );
        let graph = aube_lockfile::LockfileGraph {
            packages,
            ..Default::default()
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate_via_mirror(
                tmp.path(),
                &graph,
                Some(tmp.path()),
                AdvisoryCheckOnInstall::Off
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn run_transitive_osv_gate_via_mirror_empty_graph_is_noop() {
        // No public-npmjs entries → nothing to check. The mirror
        // should not even be opened, much less refreshed.
        let graph = aube_lockfile::LockfileGraph::default();
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            run_transitive_osv_gate_via_mirror(
                tmp.path(),
                &graph,
                Some(tmp.path()),
                AdvisoryCheckOnInstall::On
            )
            .await
            .is_ok()
        );
    }

    /// An `--offline` install checks what needs no network: a graph with
    /// nothing to ask OSV about, and a mirror synced within its window. Any
    /// other check fails under a policy that requires a verdict, and is
    /// otherwise owed rather than counted as covering the install.
    #[tokio::test]
    async fn an_offline_install_checks_only_what_needs_no_network() {
        use AdvisoryBloomCheck as Bloom;
        use AdvisoryCheck as Live;
        use AdvisoryCheckOnInstall as Mirror;
        let registry = aube_lockfile::LockfileGraph {
            packages: [(
                "lodash@4.17.21".to_string(),
                registry_pkg("lodash", "4.17.21"),
            )]
            .into(),
            ..Default::default()
        };
        let mut linked = registry_pkg("@workspace/util", "1.0.0");
        linked.local_source = Some(aube_lockfile::LocalSource::Link("../util".into()));
        let local = aube_lockfile::LockfileGraph {
            packages: [("@workspace/util@1.0.0".to_string(), linked)].into(),
            ..Default::default()
        };
        let (tmp, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (tmp, cache) = (&tmp, &cache);
        let route = move |graph, fresh, live, bloom, mirror| {
            run_post_resolve_osv_routing(
                tmp.path(),
                graph,
                aube_registry::NetworkMode::Offline,
                Some(cache.path()),
                fresh,
                false,
                live,
                mirror,
                bloom,
                false,
            )
        };
        let required = [
            (
                true,
                Live::Required,
                Bloom::Off,
                Mirror::Off,
                "advisoryCheck",
            ),
            (
                false,
                Live::On,
                Bloom::Required,
                Mirror::Off,
                "advisoryBloomCheck",
            ),
            (
                false,
                Live::On,
                Bloom::Off,
                Mirror::Required,
                "advisoryCheckOnInstall",
            ),
        ];
        for (fresh, live, bloom, mirror, setting) in required {
            let error = route(&registry, fresh, live, bloom, mirror).await;
            let error = error.expect_err(setting).to_string();
            assert!(
                error.contains("offline") && error.contains(setting),
                "{error}"
            );
            let nothing_to_ask = route(&local, fresh, live, bloom, mirror).await;
            assert_eq!(nothing_to_ask.expect(setting), AdvisoryVerdict::Vetted);
        }
        for (fresh, bloom, mirror) in [
            (true, Bloom::Off, Mirror::Off),
            (false, Bloom::On, Mirror::Off),
            (false, Bloom::Off, Mirror::On),
        ] {
            let skipped = route(&registry, fresh, Live::On, bloom, mirror).await;
            let skipped = skipped.expect("a check that is not required is skipped");
            assert_eq!(skipped, AdvisoryVerdict::Owed);
        }
        let none = route(&registry, false, Live::On, Bloom::Off, Mirror::Off).await;
        assert_eq!(none.unwrap(), AdvisoryVerdict::Unchecked);

        let index = OsvMirror::open(cache.path()).index_path();
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        let synced = |minutes_ago, version| {
            let fetched_at = aube_resolver::MinimumReleaseAge {
                limit: aube_resolver::AgeLimit::Minutes(minutes_ago),
                ..Default::default()
            }
            .cutoff();
            let advisories =
                serde_json::json!({ "lodash": [{ "id": "MAL-1", "versions": [version] }] });
            let index_file = serde_json::json!({ "fetched_at": fetched_at, "format": 2, "advisories": advisories });
            std::fs::write(&index, index_file.to_string()).unwrap();
            route(&registry, false, Live::On, Bloom::Off, Mirror::Required)
        };
        let answered = synced(1, "4.17.20").await;
        assert_eq!(
            answered.expect("a fresh mirror answers offline"),
            AdvisoryVerdict::Vetted
        );
        let flagged = synced(1, "4.17.21").await.expect_err("the mirror's hit");
        assert!(flagged.to_string().contains("lodash@4.17.21"), "{flagged}");
        let stale = synced(2 * 24 * 60, "4.17.20")
            .await
            .expect_err("a stale mirror");
        assert!(stale.to_string().contains("offline"), "{stale}");
    }
}
