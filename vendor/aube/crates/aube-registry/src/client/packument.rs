use super::body::{check_body_cap, is_retriable_status, retry_after_from};
use super::cache::*;
use super::retry_policy::{self, RetryCause, RetryPolicy};
use super::{
    PACKUMENT_ACCEPT, PACKUMENT_FULL_ACCEPT, RegistryClient, force_full_packument,
    parse_full_response,
};
use crate::{Error, NetworkMode, Packument, RegistryPackage, VersionMetadata};
use std::path::{Path, PathBuf};

/// `serde_json::from_value` sibling of `parse_full_response`'s error
/// mapping, for the paths that already hold a parsed `Value`.
///
/// These paths have no byte offset to quote — `from_value` walks an
/// in-memory tree, so there is no input text — which is why they carry
/// a JSON path (`versions.1.0.0.dist.unpackedSize`) as their locator
/// of a payload excerpt. Both answer the same question the raw serde
/// message can't: WHICH field. Reaching for the path rather than
/// re-serializing the tree matters because these are the
/// full-packument paths (`minimumReleaseAge`, time-based resolution,
/// `trustPolicy=no-downgrade`), where the document routinely runs to
/// megabytes.
fn decode_value(value: serde_json::Value, name: &str) -> Result<Packument, Error> {
    serde_path_to_error::deserialize(value).map_err(|e| {
        let path = e.path().to_string();
        Error::Decode {
            context: format!("packument {name}"),
            locator: if path.is_empty() || path == "." {
                String::new()
            } else {
                format!("at {path}")
            },
            message: e.into_inner().to_string(),
        }
    })
}

impl RegistryClient {
    pub fn cached_packument_lookup(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> CachedPackumentLookup {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let Some(cache_path) = packument_cache_path(cache_dir, name, &registry_url) else {
            return CachedPackumentLookup::default();
        };
        let Some(cached) = read_cached_packument(&cache_path) else {
            return CachedPackumentLookup::default();
        };
        if self.trusts_cached_packument(self.cache_trust(package), &cached) {
            return CachedPackumentLookup {
                outdated: cached.is_outdated(),
                packument: Some(cached.packument),
                cached: None,
            };
        }
        CachedPackumentLookup {
            packument: None,
            outdated: false,
            cached: Some(CachedPackumentLookupEntry::Abbreviated(cached)),
        }
    }

    pub fn cached_full_packument_lookup(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> CachedPackumentLookup {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let Some(cache_path) = packument_full_cache_path(cache_dir, name, &registry_url) else {
            return CachedPackumentLookup::default();
        };
        read_cached_full_packument_typed_lookup(&cache_path, self.cache_trust(package))
    }

    pub fn replace_packument_cache(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        packument: &Packument,
    ) {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let Some(cache_path) = packument_cache_path(cache_dir, name, &registry_url) else {
            return;
        };
        let cached = CachedPackument {
            format: PACKUMENT_CACHE_FORMAT,
            etag: None,
            last_modified: None,
            fetched_at: now_secs(),
            max_age_secs: None,
            packument: packument.clone(),
        };
        if let Err(e) = write_cached_packument(&cache_path, &cached) {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                "failed to write packument cache {}: {e}",
                cache_path.display()
            );
        }
    }

    /// The full-document counterpart of [`Self::replace_packument_cache`].
    pub fn replace_full_packument_cache(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        packument: &Packument,
    ) {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let Some(cache_path) = packument_full_cache_path(cache_dir, name, &registry_url) else {
            return;
        };
        let Ok(packument) = serde_json::to_value(packument) else {
            return;
        };
        if let Err(e) =
            write_cached_full_packument(&cache_path, None, None, now_secs(), None, &packument)
        {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                "failed to write packument cache {}: {e}",
                cache_path.display()
            );
        }
    }

    pub async fn fetch_packument_full_cached(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> Result<serde_json::Value, Error> {
        match self.fetch_full_packument(package, cache_dir).await {
            Err(error) if self.settles_for_cached(package, &error) => {
                let registry_url = self.registry_url_for(package);
                let path = packument_full_cache_path(cache_dir, package.name(), &registry_url);
                let trust = self.cache_trust(package);
                path.and_then(|path| read_cached_full_packument(&path))
                    .filter(|it| trust.admits(it.fetched_at, it.max_age_secs))
                    .map(|it| it.packument)
                    .ok_or(error)
            }
            fetched => fetched,
        }
    }

    async fn fetch_full_packument(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> Result<serde_json::Value, Error> {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = read_cached_full_packument(&cache_path);

        // --prefer-offline / --offline: trust any cached copy regardless of age.
        // --offline additionally forbids falling back to the network on a miss.
        let trust = self.cache_trust(package);
        if let Some(c) = cached.as_ref()
            && trust.admits(c.fetched_at, c.max_age_secs)
        {
            return Ok(cached.unwrap().packument);
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        // Single-flight: same shape as `fetch_packument_cached_with_entry`.
        // See that method's comment for the why. Keyed `full:<registry>:<name>`
        // so the full and corgi paths don't serialize through each other.
        // Released before any retry backoff sleep so waiters don't pay
        // a serialized recovery cost when the winner hits transient errors.
        let (url, registry_url) = self.packument_url(package);
        let sf_key = format!("full:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        let cached = match read_cached_full_packument(&cache_path) {
            Some(c) if trust.admits(c.fetched_at, c.max_age_secs) => {
                return Ok(c.packument);
            }
            recheck => recheck.or(cached),
        };
        let started = std::time::Instant::now();

        // Rebuild the conditional request on each retry. Held in a
        // closure so the revalidation headers are consistent across
        // attempts — a 503 retry with stale `If-None-Match` would be
        // a caching bug.
        let cached_ref = cached.as_ref();
        let label = format!("packument {name}");
        // Marks this fetch as in flight for the whole retry loop, so the
        // "still waiting" ticker can name it while the user is blocked
        // on it. Dropped on every exit path with the loop's scope.
        let _in_flight = crate::slow_metadata::begin(&label, self.fetch_policy.warn_timeout_ms);
        let mut retry = RetryPolicy::new(&self.fetch_policy, &label);
        let max_attempts = retry.max_attempts();
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, &registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT)
                    // RFC 9218: packument metadata is resolver-blocking,
                    // mark Critical so H2-aware origins prioritize it
                    // ahead of pending tarball frames.
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if let Some(c) = cached_ref {
                    if let Some(ref etag) = c.etag {
                        req = req.header("If-None-Match", etag);
                    }
                    if let Some(ref lm) = c.last_modified {
                        req = req.header("If-Modified-Since", lm);
                    }
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let status = resp.status().as_u16();
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    retry.warn_retry(
                        RetryCause::Status(status),
                        &format_args!("HTTP {status}"),
                        attempt,
                        wait,
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) => {
                    if resp.status() == reqwest::StatusCode::NOT_FOUND {
                        self.maybe_record_slow_metadata(&label, started);
                        return Err(Error::NotFound(name.to_string()));
                    }

                    if resp.status() == reqwest::StatusCode::NOT_MODIFIED
                        && let Some(c) = cached.as_ref()
                    {
                        let revalidated_max_age =
                            parse_cache_control_max_age(&resp).or(c.max_age_secs);
                        if let Err(e) = write_cached_full_packument(
                            &cache_path,
                            c.etag.as_deref(),
                            c.last_modified.as_deref(),
                            now_secs(),
                            revalidated_max_age,
                            &c.packument,
                        ) {
                            tracing::warn!(
                                code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                "failed to write packument cache {}: {e}",
                                cache_path.display()
                            );
                        }
                        self.maybe_record_slow_metadata(&label, started);
                        return Ok(c.packument.clone());
                    }

                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<serde_json::Value>(resp, &label).await {
                        Ok(packument) => {
                            if let Err(e) = write_cached_full_packument(
                                &cache_path,
                                etag.as_deref(),
                                last_modified.as_deref(),
                                now_secs(),
                                max_age_secs,
                                &packument,
                            ) {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                    "failed to write packument cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            let is_timeout = retry_policy::is_timeout_body_error(&err);
                            let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                                retry.warn_giving_up(
                                    RetryCause::BodyDecode,
                                    &err,
                                    started.elapsed(),
                                );
                                return Err(err);
                            };
                            retry.warn_retry(RetryCause::BodyDecode, &err, attempt, wait);
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if !is_last && !aube_util::agent_sandbox::is_hard_network_deny(&err) => {
                    let is_timeout = retry_policy::is_timeout_error(&err);
                    let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                        retry.warn_giving_up(RetryCause::Transport, &err, started.elapsed());
                        return Err(err.into());
                    };
                    retry.warn_retry(RetryCause::Transport, &err, attempt, wait);
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch the full (non-corgi) packument for a package and parse it
    /// into [`Packument`]. Unlike [`Self::fetch_packument_cached`], the
    /// result includes the `time` map — needed for
    /// `--resolution-mode=time-based`. Shares on-disk cache layout with
    /// [`Self::fetch_packument_full_cached`] so callers pay one network
    /// fetch for both the `aube view`-style full JSON and the time map.
    ///
    /// Hot path on warm cache: reads the cache file once and uses
    /// `sonic-rs` to deserialize the wrapper directly into the typed
    /// [`Packument`] shape in a single pass. This avoids the older
    /// `serde_json::Value` + `serde_json::from_value` round-trip, which
    /// walked the cached JSON twice on every resolver read.
    pub async fn fetch_packument_with_time_cached(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> Result<Packument, Error> {
        let name = package.name();
        // Fast path: try the warm-cache read first. Matches the
        // freshness window logic in `fetch_packument_full_cached`
        // exactly so the two APIs share revalidation behavior.
        let registry_url = self.registry_url_for(package);
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let trust = self.cache_trust(package);
        if let Some(packument) = read_cached_full_packument_typed(&cache_path, trust) {
            return Ok(packument);
        }

        // Slow path: full value round-trip covers revalidation + fresh
        // network fetches + all the ETag bookkeeping.
        // `fetch_packument_full_cached` is the single source of truth
        // for those branches; we just re-parse its `Value` into
        // `Packument` here. The one `from_value` walk this still pays
        // is amortized across the network round-trip so it doesn't
        // show up in steady-state resolves.
        let value = self.fetch_packument_full_cached(package, cache_dir).await?;
        let packument: Packument = decode_value(value, name)?;
        Ok(packument)
    }

    /// Fetch the full (non-corgi) packument fresh — no disk cache — and
    /// parse it into [`Packument`], `time` map included. The uncached
    /// sibling of [`Self::fetch_packument_with_time_cached`], for callers
    /// that need publish times (`minimumReleaseAge`, time-based mode,
    /// `trustPolicy=no-downgrade`) while deliberately running without the
    /// full-packument disk cache (`aube update`'s dist-tag freshness
    /// rule). Falling back to [`Self::fetch_packument`] there instead
    /// returns the abbreviated corgi document, whose missing `time` map
    /// silently disables the age gate at the pick site.
    pub async fn fetch_packument_with_time(
        &self,
        package: &RegistryPackage,
    ) -> Result<Packument, Error> {
        let name = package.name();
        let value = self.fetch_packument_json_fresh(package).await?;
        let packument: Packument = decode_value(value, name)?;
        Ok(packument)
    }

    pub async fn fetch_packument_with_time_cached_after_lookup(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        lookup: CachedPackumentLookup,
    ) -> Result<Packument, Error> {
        match lookup.cached {
            Some(CachedPackumentLookupEntry::Full(cached)) => {
                let fetched = self.revalidate_full_packument_typed(package, cache_dir, cached);
                match fetched.await {
                    Err(error) if self.settles_for_cached(package, &error) => {
                        let cached = self.cached_full_packument_lookup(package, cache_dir);
                        cached.packument.ok_or(error)
                    }
                    fetched => fetched,
                }
            }
            _ => {
                self.fetch_packument_with_time_cached(package, cache_dir)
                    .await
            }
        }
    }

    /// The trust history of `package` cached in `cache_dir`, however old it is.
    pub fn cached_trust_history(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> Option<crate::PackumentTrustHistory> {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let path = packument_full_cache_path(cache_dir, name, &registry_url)?;
        Some(read_cached_trust_history(&path)?.history)
    }

    /// Fetch the compact trust history (`time` map plus per-version trust
    /// evidence) for a package, backed by its own small on-disk cache. A fresh
    /// cached one answers only if it lists all of `versions`.
    ///
    /// The lockfile trust-policy validator calls this once per package
    /// *name* in the locked graph. It hits the same full-packument
    /// endpoint as [`Self::fetch_packument_with_time_cached`], but
    /// decodes only the fields the no-downgrade check reads and caches
    /// that compact shape instead of the multi-megabyte raw document —
    /// cold validations skip the `serde_json::Value` round-trip and the
    /// full-packument cache write, warm revalidations re-read kilobytes
    /// instead of megabytes per name.
    pub async fn fetch_trust_history_cached(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        versions: &[String],
    ) -> Result<crate::PackumentTrustHistory, Error> {
        let name = package.name();
        let cache_registry_url = self.registry_url_for(package);
        // Same per-origin/name file layout as the packument caches;
        // only the cache root differs (`trust-history-v2/`).
        let cache_path = packument_full_cache_path(cache_dir, name, &cache_registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let trust = self.cache_trust(package);
        let cached = read_cached_trust_history(&cache_path);
        let lists_all = |c: &CachedTrustHistory| {
            let mut all = versions.iter();
            all.all(|version| c.history.versions.contains_key(version))
        };
        if let Some(c) = &cached
            && (trust == CacheTrust::AnyAge
                || trust.admits(c.fetched_at, c.max_age_secs) && lists_all(c))
        {
            return Ok(c.history.clone());
        }
        if self.network_mode == NetworkMode::Offline {
            // A stale entry beats failing outright: offline installs
            // can't revalidate anything, and the caller already decided
            // offline installs may proceed.
            if let Some(c) = cached {
                return Ok(c.history);
            }
            return Err(Error::Offline(format!("trust history for {name}")));
        }

        let (url, registry_url) = self.packument_url(package);
        let etag = cached.as_ref().and_then(|c| c.etag.clone());
        let last_modified = cached.as_ref().and_then(|c| c.last_modified.clone());
        let label = format!("trust history {name}");
        let started = std::time::Instant::now();
        // Single attempt loop covering send *and* body decode, matching
        // `fetch_packument_full_cached`: a truncated or malformed body on
        // an otherwise-successful response is retriable, and letting it
        // through would abort trust validation for the whole install.
        let max_attempts = self.fetch_policy.retries.saturating_add(1);
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            let resp = match {
                let mut req = self
                    .authed_get_for_package(&url, &registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT);
                if let Some(ref etag) = etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(ref lm) = last_modified {
                    req = req.header("If-Modified-Since", lm);
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Ok(resp) => resp,
                Err(err) if !is_last && !aube_util::agent_sandbox::is_hard_network_deny(&err) => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                self.maybe_record_slow_metadata(&label, started);
                return Err(Error::NotFound(name.to_string()));
            }
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                if let Some(mut c) = cached {
                    c.max_age_secs = parse_cache_control_max_age(&resp).or(c.max_age_secs);
                    c.fetched_at = now_secs();
                    if let Err(e) = write_cached_trust_history(&cache_path, &c) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write trust-history cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(c.history);
                }
                // 304 without a cached entry means we never sent
                // conditional headers — a misbehaving registry. Treat as
                // a hard error rather than parsing the empty body.
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "registry returned 304 for unconditional trust-history request: {name}"
                    ),
                )));
            }

            let resp = resp.error_for_status()?;
            check_body_cap(
                &resp,
                self.fetch_policy.packument_max_bytes,
                "packument-trust-history",
            )?;
            let (etag, last_modified) = extract_cache_headers(&resp);
            let max_age_secs = parse_cache_control_max_age(&resp);
            match parse_full_response::<crate::PackumentTrustHistory>(resp, &label).await {
                Ok(history) => {
                    let to_cache = CachedTrustHistory {
                        etag,
                        last_modified,
                        fetched_at: now_secs(),
                        max_age_secs,
                        history,
                    };
                    if let Err(e) = write_cached_trust_history(&cache_path, &to_cache) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write trust-history cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(to_cache.history);
                }
                Err(err) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        label,
                        error = %err,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after body read failure",
                    );
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    pub(super) async fn revalidate_full_packument_typed(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        cached: CachedFullPackumentTyped,
    ) -> Result<Packument, Error> {
        let name = package.name();
        let trust = self.cache_trust(package);
        if trust.admits(cached.fetched_at, cached.max_age_secs) {
            return Ok(cached.packument);
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        let registry_url = self.registry_url_for(package);
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let (url, registry_url) = self.packument_url(package);

        // Single-flight: see `fetch_packument_cached_with_entry`.
        // Coalesce concurrent revalidations for the same name into one
        // network conditional-GET; later waiters re-read the warm cache.
        // Released before any retry backoff sleep so waiters don't pay
        // a serialized recovery cost when the winner hits transient errors.
        let sf_key = format!("full:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        if let Some(refreshed) = read_cached_full_packument_typed(&cache_path, trust) {
            return Ok(refreshed);
        }

        let label = format!("packument {name}");
        let started = std::time::Instant::now();
        // See `fetch_packument_full_cached` for why the in-flight guard
        // wraps the whole retry loop rather than a single attempt.
        let _in_flight = crate::slow_metadata::begin(&label, self.fetch_policy.warn_timeout_ms);
        let mut retry = RetryPolicy::new(&self.fetch_policy, &label);
        let max_attempts = retry.max_attempts();

        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, &registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT);
                if let Some(ref etag) = cached.etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(ref lm) = cached.last_modified {
                    req = req.header("If-Modified-Since", lm);
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let status = resp.status().as_u16();
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    retry.warn_retry(
                        RetryCause::Status(status),
                        &format_args!("HTTP {status}"),
                        attempt,
                        wait,
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_MODIFIED => {
                    let revalidated_max_age =
                        parse_cache_control_max_age(&resp).or(cached.max_age_secs);
                    let to_cache = if let Some(to_cache) = read_cached_full_packument(&cache_path) {
                        to_cache
                    } else {
                        let packument = serde_json::to_value(&cached.packument).map_err(|e| {
                            Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                        })?;
                        CachedFullPackument {
                            etag: cached.etag.clone(),
                            last_modified: cached.last_modified.clone(),
                            fetched_at: cached.fetched_at,
                            max_age_secs: cached.max_age_secs,
                            packument,
                        }
                    };
                    if let Err(e) = write_cached_full_packument(
                        &cache_path,
                        to_cache.etag.as_deref(),
                        to_cache.last_modified.as_deref(),
                        now_secs(),
                        revalidated_max_age,
                        &to_cache.packument,
                    ) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write packument cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(cached.packument);
                }
                Ok(resp) => {
                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<serde_json::Value>(resp, &label).await {
                        Ok(value) => {
                            if let Err(e) = write_cached_full_packument(
                                &cache_path,
                                etag.as_deref(),
                                last_modified.as_deref(),
                                now_secs(),
                                max_age_secs,
                                &value,
                            ) {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                    "failed to write packument cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                            let packument: Packument = decode_value(value, name)?;
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            let is_timeout = retry_policy::is_timeout_body_error(&err);
                            let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                                retry.warn_giving_up(
                                    RetryCause::BodyDecode,
                                    &err,
                                    started.elapsed(),
                                );
                                return Err(err);
                            };
                            retry.warn_retry(RetryCause::BodyDecode, &err, attempt, wait);
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if !is_last && !aube_util::agent_sandbox::is_hard_network_deny(&err) => {
                    let is_timeout = retry_policy::is_timeout_error(&err);
                    let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                        retry.warn_giving_up(RetryCause::Transport, &err, started.elapsed());
                        return Err(err.into());
                    };
                    retry.warn_retry(RetryCause::Transport, &err, attempt, wait);
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch the abbreviated packument for a package (corgi format).
    pub async fn fetch_packument(&self, package: &RegistryPackage) -> Result<Packument, Error> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }
        let (url, registry_url) = self.packument_url(package);
        let label = format!("packument {name}");
        let _diag_full =
            aube_util::diag::Span::new(aube_util::diag::Category::Registry, "fetch_packument")
                .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)));
        // See `fetch_packument_full_cached` for why the in-flight guard
        // wraps the whole retry loop rather than a single attempt.
        let _in_flight = crate::slow_metadata::begin(&label, self.fetch_policy.warn_timeout_ms);
        let mut retry = RetryPolicy::new(&self.fetch_policy, &label);
        let max_attempts = retry.max_attempts();
        let started = std::time::Instant::now();
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            let _diag_attempt = aube_util::diag::Span::new(
                aube_util::diag::Category::Registry,
                "packument_http_attempt",
            )
            .with_meta_fn(|| {
                format!(
                    r#"{{"name":{},"attempt":{}}}"#,
                    aube_util::diag::jstr(name),
                    attempt + 1
                )
            });
            let _attempt_send_t0 = std::time::Instant::now();
            match {
                let req = self
                    .authed_get_for_package(&url, &registry_url, name)
                    // RFC 9218: packument metadata is resolver-blocking,
                    // mark Critical so Cloudflare/Fastly H2 schedulers
                    // prioritize it ahead of pending tarball frames on
                    // the shared connection.
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if force_full_packument() {
                    req
                } else {
                    req.header("Accept", PACKUMENT_ACCEPT)
                }
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let status = resp.status().as_u16();
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    retry.warn_retry(
                        RetryCause::Status(status),
                        &format_args!("HTTP {status}"),
                        attempt,
                        wait,
                    );
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp) => {
                    aube_util::diag::event_lazy(
                        aube_util::diag::Category::Registry,
                        "packument_first_byte",
                        _attempt_send_t0.elapsed(),
                        || {
                            format!(
                                r#"{{"name":{},"status":{}}}"#,
                                aube_util::diag::jstr(name),
                                resp.status().as_u16()
                            )
                        },
                    );
                    let _diag_parse = aube_util::diag::Span::new(
                        aube_util::diag::Category::Registry,
                        "packument_body_parse",
                    )
                    .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)));
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<Packument>(resp, &label).await {
                        Ok(packument) => {
                            drop(_diag_parse);
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            let is_timeout = retry_policy::is_timeout_body_error(&err);
                            let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                                retry.warn_giving_up(
                                    RetryCause::BodyDecode,
                                    &err,
                                    started.elapsed(),
                                );
                                return Err(err);
                            };
                            retry.warn_retry(RetryCause::BodyDecode, &err, attempt, wait);
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if !is_last && !aube_util::agent_sandbox::is_hard_network_deny(&err) => {
                    let is_timeout = retry_policy::is_timeout_error(&err);
                    let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                        retry.warn_giving_up(RetryCause::Transport, &err, started.elapsed());
                        return Err(err.into());
                    };
                    retry.warn_retry(RetryCause::Transport, &err, attempt, wait);
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch a packument using a disk-backed cache:
    ///   - If a cached entry exists and is younger than PACKUMENT_TTL_SECS, return it
    ///     immediately (no network).
    ///   - Otherwise, send a conditional request with If-None-Match/If-Modified-Since.
    ///     On 304, refresh the cache timestamp and return the cached body.
    ///   - On 200, write the new packument to disk.
    pub async fn fetch_packument_cached(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
    ) -> Result<Packument, Error> {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let cache_path = packument_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = read_cached_packument(&cache_path);
        self.fetch_packument_cached_with_entry(package, cache_path, cached)
            .await
    }

    pub async fn fetch_packument_cached_after_lookup(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        lookup: CachedPackumentLookup,
    ) -> Result<Packument, Error> {
        let name = package.name();
        let registry_url = self.registry_url_for(package);
        let cache_path = packument_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = match lookup.cached {
            Some(CachedPackumentLookupEntry::Abbreviated(cached)) => Some(cached),
            _ => read_cached_packument(&cache_path),
        };
        self.fetch_packument_cached_with_entry(package, cache_path, cached)
            .await
    }

    /// [`Self::fetch_packument_cached`], with what npm's abbreviated packument leaves out of
    /// the versions that `wants_all` picks: their `libc`, their `license`, and more
    /// ([`VersionMetadata::complete`]). Each comes from its own document, a few KB where a
    /// full packument can be many MB, and stays in the cache.
    pub async fn fetch_packument_completed(
        &self,
        package: &RegistryPackage,
        cache_dir: &Path,
        wants_all: impl Fn(&VersionMetadata) -> bool,
    ) -> Result<Packument, Error> {
        let mut packument = self.fetch_packument_cached(package, cache_dir).await?;
        let mut is_changed = false;
        for (version, meta) in &mut packument.versions {
            if !wants_all(meta) {
                continue;
            }
            match self.fetch_manifest(package, version).await {
                Ok(own) => {
                    meta.complete(own);
                    is_changed = true;
                }
                Err(e) => tracing::debug!("no manifest of {}: {e}", package.at(version)),
            }
        }
        let registry_url = self.registry_url_for(package);
        let path = packument_cache_path(cache_dir, package.name(), &registry_url);
        let Some((path, cached)) = path
            .filter(|_| is_changed)
            .and_then(|path| read_cached_packument(&path).map(|cached| (path, cached)))
        else {
            return Ok(packument);
        };
        let completed = CachedPackument {
            packument,
            ..cached
        };
        if let Err(e) = write_cached_packument(&path, &completed) {
            tracing::debug!("failed to complete {}: {e}", path.display());
        }
        Ok(completed.packument)
    }

    /// What the registry has of one version alone, or in its full packument if it has no such
    /// documents.
    async fn fetch_manifest(
        &self,
        package: &RegistryPackage,
        version: &str,
    ) -> Result<VersionMetadata, Error> {
        match self.fetch_single_version_metadata(package, version).await {
            Err(e) if e.may_lack_version_documents() => {
                let exact = self.fetch_exact_version_packument(package, version).await?;
                Ok(exact.metadata)
            }
            own => own,
        }
    }

    pub(super) async fn fetch_packument_cached_with_entry(
        &self,
        package: &RegistryPackage,
        cache_path: PathBuf,
        cached: Option<CachedPackument>,
    ) -> Result<Packument, Error> {
        let fetched = self.fetch_abbreviated_packument(package, cache_path.clone(), cached);
        match fetched.await {
            Err(error) if self.settles_for_cached(package, &error) => {
                let trust = self.cache_trust(package);
                read_cached_packument(&cache_path)
                    .filter(|it| self.trusts_cached_packument(trust, it))
                    .map(|it| it.packument)
                    .ok_or(error)
            }
            fetched => fetched,
        }
    }

    async fn fetch_abbreviated_packument(
        &self,
        package: &RegistryPackage,
        cache_path: PathBuf,
        cached: Option<CachedPackument>,
    ) -> Result<Packument, Error> {
        let name = package.name();
        // Fast path: trust the cache if it's still fresh.
        // Move out of the wrapper to avoid cloning the Packument.
        // --prefer-offline / --offline extend "fresh" to "any cached entry"
        // so we skip revalidation and, for --offline, the network entirely.
        let trust = self.cache_trust(package);
        if let Some(c) = cached.as_ref()
            && self.trusts_cached_packument(trust, c)
        {
            return Ok(cached.unwrap().packument);
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        // Single-flight: when a pre-resolver speculative prefetch and
        // the resolver's BFS both ask for the same name within the
        // same install, the first one to land here does the network
        // fetch + cache write. The second one blocks on the per-name
        // tokio Mutex and re-reads the (now warm) disk cache on
        // wake-up, skipping the duplicate GET entirely. Keyed by
        // `corgi:<registry>:<name>` so corgi and full caches stay
        // independent. Drops the std lock immediately — only the
        // tokio Mutex is held across the network await.
        //
        // Released before any retry backoff sleep so a winner stuck
        // in exponential backoff against a flaky registry doesn't
        // serialize the recovery of N concurrent waiters behind it.
        let (url, registry_url) = self.packument_url(package);
        let sf_key = format!("corgi:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        // Re-read the cache under the lock — another task may have
        // populated it while we waited. Costs one disk read per
        // coalesced caller but saves a full HTTP round-trip.
        let cached = match read_cached_packument(&cache_path) {
            Some(c) if self.trusts_cached_packument(trust, &c) => {
                return Ok(c.packument);
            }
            recheck => recheck.or(cached),
        };

        // Normally we ask for the abbreviated (corgi) response so we
        // get a smaller payload. See `force_full_packument()` for why
        // this escape hatch exists — it is strictly a BATS/fixture
        // workaround, never a user-facing tunable.
        //
        // Revalidation headers are rebuilt per attempt (same contract
        // as `fetch_packument_full_cached`) so retries on 503 keep
        // using the correct `If-None-Match` / `If-Modified-Since`
        // without silently stripping cache hints.
        let cached_ref = cached.as_ref();
        let label = format!("packument {name}");
        // Marks this fetch as in flight for the whole retry loop, so the
        // "still waiting" ticker can name it while the user is blocked
        // on it. Dropped on every exit path with the loop's scope.
        let _in_flight = crate::slow_metadata::begin(&label, self.fetch_policy.warn_timeout_ms);
        let mut retry = RetryPolicy::new(&self.fetch_policy, &label);
        let max_attempts = retry.max_attempts();
        let started = std::time::Instant::now();
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, &registry_url, name)
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if !force_full_packument() {
                    req = req.header("Accept", PACKUMENT_ACCEPT);
                }
                if let Some(c) = cached_ref {
                    if let Some(ref etag) = c.etag {
                        req = req.header("If-None-Match", etag);
                    }
                    if let Some(ref lm) = c.last_modified {
                        req = req.header("If-Modified-Since", lm);
                    }
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let status = resp.status().as_u16();
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    retry.warn_retry(
                        RetryCause::Status(status),
                        &format_args!("HTTP {status}"),
                        attempt,
                        wait,
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp)
                    if resp.status() == reqwest::StatusCode::NOT_MODIFIED && cached.is_some() =>
                {
                    let c = cached.as_ref().unwrap();
                    let revalidated_max_age = parse_cache_control_max_age(&resp).or(c.max_age_secs);
                    let to_cache = CachedPackument {
                        format: c.format,
                        etag: c.etag.clone(),
                        last_modified: c.last_modified.clone(),
                        fetched_at: now_secs(),
                        max_age_secs: revalidated_max_age,
                        packument: c.packument.clone(),
                    };
                    if let Err(e) = write_cached_packument(&cache_path, &to_cache) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write packument cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(c.packument.clone());
                }
                Ok(resp) => {
                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);

                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<Packument>(resp, &label).await {
                        Ok(packument) => {
                            let to_cache = CachedPackument {
                                format: PACKUMENT_CACHE_FORMAT,
                                etag,
                                last_modified,
                                fetched_at: now_secs(),
                                max_age_secs,
                                packument: packument.clone(),
                            };
                            if let Err(e) = write_cached_packument(&cache_path, &to_cache) {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                    "failed to write packument cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            let is_timeout = retry_policy::is_timeout_body_error(&err);
                            let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                                retry.warn_giving_up(
                                    RetryCause::BodyDecode,
                                    &err,
                                    started.elapsed(),
                                );
                                return Err(err);
                            };
                            retry.warn_retry(RetryCause::BodyDecode, &err, attempt, wait);
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Err(err) if !is_last && !aube_util::agent_sandbox::is_hard_network_deny(&err) => {
                    let is_timeout = retry_policy::is_timeout_error(&err);
                    let Some(wait) = retry.next_backoff(is_timeout, attempt) else {
                        retry.warn_giving_up(RetryCause::Transport, &err, started.elapsed());
                        return Err(err.into());
                    };
                    retry.warn_retry(RetryCause::Transport, &err, attempt, wait);
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }
}
