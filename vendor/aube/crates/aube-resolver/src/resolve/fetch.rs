use crate::{Error, FxHashMap, FxHashSet, Resolver};
use aube_registry::client::{CachedPackumentLookup, RegistryClient};
use aube_registry::{NetworkMode, Packument, RegistryPackage, VersionTrustMetadata};
use aube_util::adaptive::AdaptiveLimit;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// Bound synchronous cache reads and JSON parsing independently from registry
/// capacity. The permit moves into `spawn_blocking` so cancellation cannot
/// release it while the blocking task is still running.
static PACKUMENT_CACHE_IO: LazyLock<Arc<tokio::sync::Semaphore>> = LazyLock::new(|| {
    let concurrency = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 32));
    Arc::new(tokio::sync::Semaphore::new(concurrency))
});

/// Spawns and tracks in-flight packument fetches.
///
/// Owns the `JoinSet` of running fetch tasks plus the bookkeeping the
/// resolver needs to dedupe spawns (`active_fetches`).
///
/// Pre-clones the immutable Resolver bits the spawn body needs so
/// `ensure_fetch` doesn't need a `&Resolver` borrow at call time —
/// keeping it compatible with the BFS loop's `&mut self.resolver.cache`
/// access pattern.
pub(super) struct FetchScheduler {
    in_flight: JoinSet<(FetchKey, Result<FetchResult, Error>)>,
    active_fetches: FxHashSet<FetchKey>,
    task_keys: FxHashMap<tokio::task::Id, FetchKey>,
    /// Packages whose packument the registry answered on this run, so it has no newer one.
    pub(super) live: FxHashSet<RegistryPackage>,
    /// How many packuments the resolve got, and how long it waited for them.
    pub(super) fetched: u32,
    pub(super) waited: Duration,
    sem: Arc<AdaptiveLimit>,
    client: Arc<RegistryClient>,
    cache_dir: Option<PathBuf>,
    full_cache_dir: Option<PathBuf>,
    need: PackumentNeed,
}

/// What a resolve reads from packuments. It picks the document fetched and
/// whether a cached copy of the other document answers a miss in place of a
/// registry request (`--prefer-offline`, `--offline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PackumentNeed {
    /// The abbreviated document carries every field read.
    Abbreviated,
    /// The full document, for a field the abbreviated one leaves out:
    /// npm's lockfile records `license`.
    Metadata,
    /// The full document's `time` map (the age gate, time-based resolution,
    /// `trustPolicy=no-downgrade`).
    Time,
}

impl PackumentNeed {
    pub(super) fn reads_full(self) -> bool {
        self != Self::Abbreviated
    }

    pub(super) fn needs_time(self) -> bool {
        self == Self::Time
    }

    /// The full document holds everything the abbreviated one does, so it
    /// stands in whenever the cache is trusted over the registry. The
    /// abbreviated one leaves `license` unknown, which beats failing only
    /// when the registry cannot answer: under `--offline`, or once a request
    /// got no answer at all (`unreachable`). It never stands in for `time`.
    fn other_document_stands_in(self, mode: NetworkMode, unreachable: bool) -> bool {
        let cache_only = unreachable || mode == NetworkMode::Offline;
        match self {
            Self::Abbreviated => cache_only || mode == NetworkMode::PreferOffline,
            Self::Metadata => cache_only,
            Self::Time => false,
        }
    }
}

pub(super) type TrustHistory = std::collections::BTreeMap<String, VersionTrustMetadata>;
pub(super) type FetchResult = (
    RegistryPackage,
    Packument,
    FetchSource,
    Option<TrustHistory>,
);
pub(super) type FetchOutcome =
    Option<Result<(FetchKey, Result<FetchResult, Error>), tokio::task::JoinError>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum FetchKey {
    Full(RegistryPackage),
    Exact(RegistryPackage, String),
    /// The manifest of one version, from the registry's endpoint for it.
    Manifest(RegistryPackage, String),
}

/// Where a landed packument came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchSource {
    Disk,
    Network,
    Exact,
    Manifest,
}

impl FetchScheduler {
    pub(super) fn new(resolver: &Resolver, sem: Arc<AdaptiveLimit>, need: PackumentNeed) -> Self {
        Self {
            in_flight: JoinSet::new(),
            active_fetches: FxHashSet::default(),
            task_keys: FxHashMap::default(),
            live: FxHashSet::default(),
            fetched: 0,
            waited: Duration::ZERO,
            sem,
            client: resolver.client.clone(),
            cache_dir: resolver.packument_cache_dir.clone(),
            full_cache_dir: resolver.packument_full_cache_dir.clone(),
            need,
        }
    }

    pub(super) fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Whether an exact request for any version of `package` is still running.
    /// A successful exact response can supersede a retained full-fetch error
    /// by proving the package is reachable and requiring a fresh full fetch.
    pub(super) fn has_active_exact_fetch(&self, package: &RegistryPackage) -> bool {
        self.active_fetches
            .iter()
            .any(|key| matches!(key, FetchKey::Exact(active, _) if active == package))
    }

    fn inputs(&self, package: &RegistryPackage, force_refresh: bool) -> FetchInputs {
        FetchInputs {
            package: package.clone(),
            client: self.client.clone(),
            cache_dir: self.cache_dir.clone(),
            full_cache_dir: self.full_cache_dir.clone(),
            sem: self.sem.clone(),
            need: self.need,
            force_refresh,
        }
    }

    /// Spawn a full fetch for `package` unless one was already scheduled.
    ///
    /// The caller is responsible for the resolver-cache gate — passing
    /// one that's already in the cache wastes a spawn but is
    /// otherwise harmless.
    pub(super) fn ensure_fetch(&mut self, package: &RegistryPackage, force_refresh: bool) {
        let key = FetchKey::Full(package.clone());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.inputs(package, force_refresh);
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            let result = fetch_one_packument(inputs).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Fetch `package` for a caller that waits for it, past what the resolver's cache holds.
    pub(super) async fn fetch_again(
        &mut self,
        package: &RegistryPackage,
    ) -> Result<FetchResult, Error> {
        let start = Instant::now();
        let fetched = fetch_one_packument(self.inputs(package, false)).await;
        self.waited += start.elapsed();
        self.fetched += 1;
        if let Ok((_, _, FetchSource::Network, _)) = fetched {
            self.live.insert(package.clone());
        }
        fetched
    }

    /// Fetch an exact optional dependency without retaining every historical
    /// version's dependency metadata. The full document is decoded into its
    /// publish-time/trust subset so policy checks keep their semantics.
    pub(super) fn ensure_exact_optional_fetch(&mut self, package: &RegistryPackage, version: &str) {
        let key = FetchKey::Exact(package.clone(), version.to_string());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.inputs(package, false);
        let version = version.to_string();
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            let result = fetch_exact_optional_packument(inputs, version).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Fetch what one version of `package` declares, a few KB where a full document can be
    /// tens of MB.
    pub(super) fn ensure_manifest_fetch(&mut self, package: &RegistryPackage, version: &str) {
        let key = FetchKey::Manifest(package.clone(), version.to_string());
        if !self.active_fetches.insert(key.clone()) {
            return;
        }
        let inputs = self.inputs(package, false);
        let version = version.to_string();
        let task_key = key.clone();
        let handle = self.in_flight.spawn(async move {
            let result = fetch_manifest(inputs, version).await;
            (task_key, result)
        });
        self.task_keys.insert(handle.id(), key);
    }

    /// Wait for the next in-flight fetch to complete.
    pub(super) async fn join_next(&mut self) -> FetchOutcome {
        match self.in_flight.join_next_with_id().await {
            Some(Ok((id, outcome))) => {
                self.task_keys.remove(&id);
                self.active_fetches.remove(&outcome.0);
                Some(Ok(outcome))
            }
            Some(Err(error)) => {
                if let Some(key) = self.task_keys.remove(&error.id()) {
                    self.active_fetches.remove(&key);
                }
                Some(Err(error))
            }
            None => None,
        }
    }

    pub(super) async fn drain(&mut self) {
        while self.join_next().await.is_some() {}
    }
}

/// Inputs the packument-fetch task needs once it's spawned.
///
/// All fields are owned/`Arc`-cloned so the future can be moved into
/// the resolver's `JoinSet` without borrowing the outer scope.
#[derive(Clone)]
struct FetchInputs {
    package: RegistryPackage,
    client: Arc<RegistryClient>,
    cache_dir: Option<PathBuf>,
    full_cache_dir: Option<PathBuf>,
    sem: Arc<AdaptiveLimit>,
    need: PackumentNeed,
    /// Ignore an apparently fresh full-packument disk entry because a newer
    /// compact response proved that it is incomplete.
    force_refresh: bool,
}

/// Body of the per-packument fetch task spawned by the resolver.
///
/// Returns the result source so callers can distinguish incomplete local
/// metadata from a live registry response.
async fn fetch_one_packument(inputs: FetchInputs) -> Result<FetchResult, Error> {
    let FetchInputs {
        package,
        client,
        cache_dir,
        full_cache_dir,
        sem,
        need,
        force_refresh,
    } = inputs;
    let name = package.name();
    let full_packuments = need.reads_full();
    let _diag_span =
        aube_util::diag::Span::new(aube_util::diag::Category::Resolver, "packument_fetch")
            .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)));
    let _diag_inflight = aube_util::diag::inflight(aube_util::diag::Slot::Pack);
    let cache_lookup_dir = if full_packuments {
        full_cache_dir.clone()
    } else {
        cache_dir.clone()
    };
    let mut cached = match cache_lookup_dir {
        Some(dir) => {
            read_cached_packument(&client, &package, dir, full_packuments, force_refresh).await?
        }
        None => Default::default(),
    };
    // An entry an older parse wrote (`--offline` only) answers after the
    // other tier.
    let mut last_resort = if cached.outdated {
        cached.packument.take()
    } else {
        None
    };
    if let Some(packument) = cached.packument.take() {
        aube_util::diag::instant_lazy(
            aube_util::diag::Category::Resolver,
            "packument_disk_hit",
            || {
                format!(
                    r#"{{"name":{},"versions":{}}}"#,
                    aube_util::diag::jstr(name),
                    packument.versions.len()
                )
            },
        );
        return Ok((package, packument, FetchSource::Disk, None));
    }
    // The other tier's copy answers the miss where `other_document_stands_in`
    // allows it: here in a cache-trusting mode, after the request below when
    // the registry gave no answer. Never written to this tier: an abbreviated
    // document there would pass for one carrying `license` and `time`.
    let other_tier = if full_packuments {
        cache_dir.clone()
    } else {
        full_cache_dir.clone()
    };
    let stands_in = |unreachable| {
        !force_refresh && need.other_document_stands_in(client.network_mode(), unreachable)
    };
    if stands_in(false)
        && let Some(dir) = other_tier.clone()
    {
        let other = read_cached_packument(&client, &package, dir, !full_packuments, false).await?;
        match other.packument {
            Some(packument) if !other.outdated => {
                tracing::debug!("{name}: no {need:?} packument cached; read the other tier's");
                return Ok((package, packument, FetchSource::Disk, None));
            }
            Some(packument) => {
                last_resort.get_or_insert(packument);
            }
            None => {}
        }
    }
    if let Some(packument) = last_resort {
        tracing::debug!("{name}: only an entry an older parse wrote is cached");
        return Ok((package, packument, FetchSource::Disk, None));
    }
    // The adaptive limit models registry capacity. Local metadata does not
    // consume that capacity and must not queue behind slow HTTP requests.
    let permit_wait = std::time::Instant::now();
    let permit = sem.acquire().await;
    let permit_wait_ms = permit_wait.elapsed();
    if permit_wait_ms.as_millis() > 1 {
        aube_util::diag::event_lazy(
            aube_util::diag::Category::Resolver,
            "packument_permit_wait",
            permit_wait_ms,
            || format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)),
        );
    }
    aube_util::diag::attribute_wait(aube_util::diag::Slot::Pack, name, permit_wait_ms);
    let _holder_guard = aube_util::diag::register_holder(aube_util::diag::Slot::Pack, name);
    let fetch_outcome = if full_packuments {
        match full_cache_dir.as_ref() {
            Some(dir) => {
                client
                    .fetch_packument_with_time_cached_after_lookup(&package, dir, cached)
                    .await
            }
            // No full-packument disk cache (update's dist-tag freshness
            // rule) still needs the `time` map: the corgi fallback here
            // silently disabled the `minimumReleaseAge` gate, because a
            // version with no publish time bypasses the cutoff at the
            // pick site.
            None => client.fetch_packument_with_time(&package).await,
        }
    } else if let Some(ref dir) = cache_dir {
        client
            .fetch_packument_cached_after_lookup(&package, dir, cached)
            .await
    } else {
        client.fetch_packument(&package).await
    };
    let packument = match fetch_outcome {
        Ok(p) => {
            permit.record_success();
            p
        }
        Err(e) => {
            if e.is_throttle() {
                permit.record_throttle();
            } else {
                permit.record_cancelled();
            }
            if e.is_unreachable()
                && !stands_in(false)
                && stands_in(true)
                && let Some(dir) = other_tier
                && let Some(packument) =
                    read_cached_packument(&client, &package, dir, !full_packuments, false)
                        .await?
                        .packument
            {
                tracing::debug!("{name}: registry unreachable; read the other tier's for {need:?}");
                return Ok((package, packument, FetchSource::Disk, None));
            }
            let (name, why) = (name.to_string(), e.to_string());
            return Err(match e {
                aube_registry::Error::NotFound(_) => Error::Unpublished(name, why),
                _ => Error::Registry(name, why),
            });
        }
    };
    aube_util::diag::instant_lazy(
        aube_util::diag::Category::Resolver,
        "packument_network_hit",
        || {
            format!(
                r#"{{"name":{},"versions":{}}}"#,
                aube_util::diag::jstr(name),
                packument.versions.len()
            )
        },
    );
    Ok((package, packument, FetchSource::Network, None))
}

async fn fetch_manifest(inputs: FetchInputs, version: String) -> Result<FetchResult, Error> {
    let package = inputs.package.clone();
    let permit = inputs.sem.acquire().await;
    let fetched = inputs
        .client
        .fetch_single_version_metadata(&package, &version)
        .await;
    match fetched {
        Ok(manifest) => {
            permit.record_success();
            Ok(one_manifest(package, version, manifest))
        }
        Err(e) => {
            if e.is_throttle() {
                permit.record_throttle();
            } else {
                permit.record_cancelled();
            }
            // What the lockfile records can stand, so a registry that is out of reach or has
            // too much to do gets no larger request.
            if !e.may_lack_version_documents() {
                return Err(Error::Registry(package.name().to_string(), e.to_string()));
            }
            fetch_exact_optional_packument(inputs, version).await
        }
    }
}

fn one_manifest(
    package: RegistryPackage,
    version: String,
    manifest: aube_registry::VersionMetadata,
) -> FetchResult {
    let packument = Packument {
        name: package.name().to_string(),
        modified: None,
        versions: [(version, manifest)].into(),
        dist_tags: Default::default(),
        time: Default::default(),
    };
    (package, packument, FetchSource::Manifest, None)
}

/// Look `package` up in one packument cache tier off the async runtime.
/// `invalidate` drops a full-tier entry a newer compact response proved
/// incomplete before the read.
async fn read_cached_packument(
    client: &Arc<RegistryClient>,
    package: &RegistryPackage,
    dir: PathBuf,
    full: bool,
    invalidate: bool,
) -> Result<CachedPackumentLookup, Error> {
    let cache_io_permit = Arc::clone(&PACKUMENT_CACHE_IO)
        .acquire_owned()
        .await
        .map_err(|e| Error::Registry(package.name().to_string(), e.to_string()))?;
    let lookup_client = Arc::clone(client);
    let lookup = package.clone();
    tokio::task::spawn_blocking(move || {
        let _cache_io_permit = cache_io_permit;
        if !full {
            return lookup_client.cached_packument_lookup(&lookup, &dir);
        }
        if invalidate {
            lookup_client.invalidate_full_packument_cache(&lookup, &dir);
        }
        lookup_client.cached_full_packument_lookup(&lookup, &dir)
    })
    .await
    .map_err(|e| {
        Error::Registry(
            package.name().to_string(),
            format!("packument cache lookup: {e}"),
        )
    })
}

async fn fetch_exact_optional_packument(
    inputs: FetchInputs,
    version: String,
) -> Result<FetchResult, Error> {
    let permit = inputs.sem.acquire().await;
    let package = inputs.package.clone();
    let fetched = inputs
        .client
        .fetch_exact_version_packument(&package, &version)
        .await;
    match fetched {
        Ok(exact) => {
            permit.record_success();
            let mut versions = std::collections::BTreeMap::new();
            versions.insert(version, exact.metadata);
            let name = package.name().to_string();
            Ok((
                package,
                Packument {
                    name,
                    modified: None,
                    versions,
                    dist_tags: std::collections::BTreeMap::new(),
                    time: exact.history.time,
                },
                FetchSource::Exact,
                Some(exact.history.versions),
            ))
        }
        Err(err) => {
            tracing::debug!(
                "compact exact metadata fetch failed for optional dep {}; falling back to full packument: {err}",
                package.at(&version)
            );
            permit.record_cancelled();
            let fallback_inputs = inputs.clone();
            let mode = inputs.client.network_mode();
            let fallback = fetch_one_packument(inputs).await?;
            // Offline there is nothing to replace the cached document with.
            let is_old = fallback.2 == FetchSource::Disk && mode != NetworkMode::Offline;
            let full = if is_old && !fallback.1.versions.contains_key(&version) {
                let mut refresh_inputs = fallback_inputs;
                refresh_inputs.force_refresh = true;
                fetch_one_packument(refresh_inputs).await?
            } else {
                fallback
            };
            if full.1.versions.contains_key(&version) {
                return Ok(full);
            }
            let missing = crate::error::no_match_for(&version, &full.1, mode);
            Err(Error::NoMatch(Box::new(missing)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve_registry_responses(
        bodies: Vec<Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        serve_answers("200 OK", bodies).await
    }

    async fn serve_answers(
        status: &'static str,
        bodies: Vec<Vec<u8>>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let registry = format!("http://{}/", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let server = {
            let requests = Arc::clone(&requests);
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let request = requests.fetch_add(1, Ordering::Relaxed);
                    let body = bodies[request.min(bodies.len() - 1)].clone();
                    tokio::spawn(async move {
                        let mut buf = [0_u8; 2048];
                        let _ = socket.read(&mut buf).await;
                        let response = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        );
                        socket.write_all(response.as_bytes()).await.unwrap();
                        socket.write_all(&body).await.unwrap();
                    });
                }
            })
        };
        (registry, requests, server)
    }

    async fn serve_registry(
        body: Vec<u8>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        serve_registry_responses(vec![body]).await
    }

    fn packument(versions: &[&str]) -> Packument {
        let manifests: serde_json::Map<_, _> = versions
            .iter()
            .map(|v| {
                (
                    v.to_string(),
                    serde_json::json!({ "name": "shared", "version": v }),
                )
            })
            .collect();
        serde_json::from_value(serde_json::json!({
            "name": "shared",
            "versions": manifests,
            "dist-tags": { "latest": versions.last() },
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn completed_full_fetch_can_force_refresh_a_fresh_disk_entry() {
        let fresh = serde_json::to_vec(&packument(&["1.0.0", "2.0.0"])).unwrap();
        let (registry, requests, server) = serve_registry(fresh).await;

        let shared = RegistryPackage::configured("shared");
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        client.replace_full_packument_cache(&shared, cache.path(), &packument(&["1.0.0"]));
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler =
            FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), PackumentNeed::Time);

        scheduler.ensure_fetch(&shared, false);
        let Some(Ok((FetchKey::Full(_), Ok((_, first, _, _))))) = scheduler.join_next().await
        else {
            panic!("cached full fetch did not complete");
        };
        assert_eq!(first.versions.len(), 1);
        assert_eq!(requests.load(Ordering::Relaxed), 0);

        scheduler.ensure_fetch(&shared, true);
        let Some(Ok((FetchKey::Full(_), Ok((_, refreshed, _, _))))) = scheduler.join_next().await
        else {
            panic!("forced full refresh did not restart");
        };
        assert!(refreshed.versions.contains_key("2.0.0"));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn disk_metadata_does_not_wait_for_a_network_permit() {
        let shared = RegistryPackage::configured("shared");
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new("https://registry.npmjs.org"));
        client.replace_packument_cache(&shared, cache.path(), &packument(&["1.0.0"]));
        let limiter = AdaptiveLimit::new(1, 1, 1);
        let held_network_permit = limiter.acquire().await;
        let resolver = Resolver::new(client).with_packument_cache(cache.path().to_path_buf());
        let mut scheduler = FetchScheduler::new(&resolver, limiter, PackumentNeed::Abbreviated);

        scheduler.ensure_fetch(&shared, false);
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(1), scheduler.join_next())
                .await
                .expect("disk lookup queued behind the network permit");
        let Some(Ok((FetchKey::Full(_), Ok((_, _, source, _))))) = outcome else {
            panic!("disk fetch did not complete");
        };
        assert_eq!(source, FetchSource::Disk);
        drop(held_network_permit);
    }

    #[tokio::test]
    async fn missing_exact_version_fallback_returns_a_terminal_error() {
        let body = serde_json::to_vec(&serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" }
            },
            "dist-tags": { "latest": "1.0.0" },
            "time": { "1.0.0": "2024-01-01T00:00:00.000Z" }
        }))
        .unwrap();
        let (registry, requests, server) = serve_registry(body).await;
        let resolver = Resolver::new(Arc::new(RegistryClient::new(&registry)));
        let mut scheduler =
            FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), PackumentNeed::Time);

        scheduler.ensure_exact_optional_fetch(&RegistryPackage::configured("shared"), "2.0.0");
        let Some(Ok((FetchKey::Exact(_, version), Err(Error::NoMatch(missing))))) =
            scheduler.join_next().await
        else {
            panic!("missing exact version did not return a terminal error");
        };
        assert_eq!(version, "2.0.0");
        assert_eq!((&*missing.name, &*missing.range), ("shared", "2.0.0"));
        assert_eq!(missing.available, ["1.0.0"]);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_busy_registry_gets_no_larger_request_than_the_one_for_a_manifest() {
        let answer = serve_answers("429 Too Many Requests", vec![Vec::new()]).await;
        let (registry, requests, server) = answer;
        let client = RegistryClient::new(&registry).with_quick_retries(0);
        let resolver = Resolver::new(Arc::new(client));
        let mut scheduler =
            FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), PackumentNeed::Time);

        scheduler.ensure_manifest_fetch(&RegistryPackage::configured("shared"), "1.0.0");
        let Some(Ok((FetchKey::Manifest(..), Err(Error::Registry(..))))) =
            scheduler.join_next().await
        else {
            panic!("the lockfile's own record was not left to stand");
        };
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn exact_fallback_refreshes_an_incomplete_disk_entry() {
        let incomplete = serde_json::from_value(serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" }
            },
            "dist-tags": { "latest": "1.0.0" },
            "time": { "1.0.0": "2024-01-01T00:00:00.000Z" }
        }))
        .unwrap();
        let refreshed = serde_json::to_vec(&serde_json::json!({
            "name": "shared",
            "versions": {
                "1.0.0": { "name": "shared", "version": "1.0.0" },
                "2.0.0": { "name": "shared", "version": "2.0.0" }
            },
            "dist-tags": { "latest": "2.0.0" },
            "time": {
                "1.0.0": "2024-01-01T00:00:00.000Z",
                "2.0.0": "2024-02-01T00:00:00.000Z"
            }
        }))
        .unwrap();
        let compact_miss = serde_json::to_vec(&incomplete).unwrap();
        let (registry, requests, server) =
            serve_registry_responses(vec![compact_miss, refreshed]).await;
        let cache = tempfile::tempdir().unwrap();
        let client = Arc::new(RegistryClient::new(&registry));
        let shared = RegistryPackage::configured("shared");
        client.replace_full_packument_cache(&shared, cache.path(), &incomplete);
        let resolver = Resolver::new(client).with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler =
            FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), PackumentNeed::Time);

        scheduler.ensure_exact_optional_fetch(&RegistryPackage::configured("shared"), "2.0.0");
        let Some(Ok((FetchKey::Exact(_, _), Ok((_, packument, source, _))))) =
            scheduler.join_next().await
        else {
            panic!("forced exact fallback refresh did not complete");
        };
        assert!(packument.versions.contains_key("2.0.0"));
        assert_eq!(source, FetchSource::Network);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn an_exact_miss_keeps_the_cached_document_offline() {
        let cache = tempfile::tempdir().unwrap();
        let offline = RegistryClient::new("http://127.0.0.1:0/");
        let client = Arc::new(offline.with_network_mode(NetworkMode::Offline));
        let shared = RegistryPackage::configured("shared");
        client.replace_full_packument_cache(&shared, cache.path(), &packument(&["1.0.0"]));
        let resolver = Resolver::new(Arc::clone(&client))
            .with_packument_full_cache(cache.path().to_path_buf());
        let mut scheduler =
            FetchScheduler::new(&resolver, AdaptiveLimit::new(1, 1, 1), PackumentNeed::Time);

        scheduler.ensure_exact_optional_fetch(&shared, "2.0.0");
        let fetched = scheduler.join_next().await;
        assert!(
            matches!(&fetched, Some(Ok((_, Err(Error::NoMatch(it))))) if it.is_offline),
            "{fetched:?}"
        );
        let cached = client.cached_full_packument_lookup(&shared, cache.path());
        assert!(cached.packument.is_some(), "the document is gone");
    }

    async fn panic_fetch(key: FetchKey) -> (FetchKey, Result<FetchResult, Error>) {
        let _ = key;
        panic!("simulated fetch panic");
    }

    #[tokio::test]
    async fn join_error_releases_the_active_fetch_key() {
        let resolver = Resolver::new(Arc::new(RegistryClient::new("http://127.0.0.1:0")));
        let mut scheduler = FetchScheduler::new(
            &resolver,
            AdaptiveLimit::new(1, 1, 1),
            PackumentNeed::Abbreviated,
        );
        let key = FetchKey::Full(RegistryPackage::configured("shared"));
        scheduler.active_fetches.insert(key.clone());
        let handle = scheduler.in_flight.spawn(panic_fetch(key.clone()));
        scheduler.task_keys.insert(handle.id(), key.clone());

        assert!(matches!(scheduler.join_next().await, Some(Err(_))));
        assert!(!scheduler.active_fetches.contains(&key));
        assert!(scheduler.task_keys.is_empty());
    }

    #[test]
    fn active_exact_fetch_is_reported_by_package() {
        let resolver = Resolver::new(Arc::new(RegistryClient::new("http://127.0.0.1:0")));
        let mut scheduler = FetchScheduler::new(
            &resolver,
            AdaptiveLimit::new(1, 1, 1),
            PackumentNeed::Abbreviated,
        );
        let shared = RegistryPackage::configured("shared");
        scheduler
            .active_fetches
            .insert(FetchKey::Exact(shared.clone(), "1.0.0".to_string()));

        assert!(scheduler.has_active_exact_fetch(&shared));
        assert!(!scheduler.has_active_exact_fetch(&RegistryPackage::configured("other")));
    }
}
