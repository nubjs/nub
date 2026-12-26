//! Checks the versions a lockfile holds against `minimumReleaseAge` and
//! `trustPolicy`. Another run picked them, perhaps under other settings.

use crate::trust::{TrustCheckError, TrustDowngradeDetails, check_no_downgrade_history};
use crate::{MinimumReleaseAge, TrustCheck};
use aube_registry::client::{PublishTime, PublishedVersions, RegistryClient};
use aube_registry::{Error, PackumentTrustHistory, RegistryPackage};
use aube_store::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Packages asked about at a time, as in pnpm.
const CONCURRENCY: usize = 64;

/// The packuments in short that the trust check compares.
const TRUST_HISTORY_SUBDIR: &str = "trust-history-v2";

/// Versions a message names, as in pnpm.
pub const LISTED: usize = 20;

pub fn listed(lines: impl ExactSizeIterator<Item = String>, separator: &str) -> String {
    let more = lines.len().saturating_sub(LISTED);
    let mut lines: Vec<String> = lines.take(LISTED).collect();
    if more > 0 {
        lines.push(format!("…and {more} more"));
    }
    lines.join(separator)
}

/// Names the versions that passed the age limit, the trust check or both only because
/// their registry keeps no publish times.
pub fn warn_undated(limit: bool, trust: bool, versions: &BTreeSet<String>) {
    let policies = match (limit, trust) {
        (true, true) => "minimumReleaseAge and trustPolicy weren't",
        (_, false) => "minimumReleaseAge wasn't",
        (false, _) => "trustPolicy wasn't",
    };
    if !versions.is_empty() {
        tracing::warn!(
            code = aube_codes::warnings::WARN_AUBE_RELEASE_AGE_MISSING_TIME,
            "{policies} checked for {}, because the registry keeps no publish times",
            listed(versions.iter().cloned(), ", ")
        );
    }
}

/// A registry version that a lockfile holds.
#[derive(Clone, Debug)]
pub struct LockedVersion {
    pub package: RegistryPackage,
    pub version: String,
    pub integrity: Option<String>,
    /// Where the lockfile downloads it from, if it says.
    pub tarball_url: Option<String>,
    /// Whether this install links it, and so downloads it if it has to.
    pub linked: bool,
}

impl LockedVersion {
    pub fn spec(&self) -> String {
        self.package.at(&self.version)
    }

    fn of(&self) -> (&RegistryPackage, &str) {
        (&self.package, &self.version)
    }
}

pub struct LockedCheck {
    pub client: Arc<RegistryClient>,
    /// Where what is learned about a version is kept, beside the packuments.
    pub cache_dir: PathBuf,
    /// The store this install downloads into, `None` when it links nothing.
    pub store: Option<Arc<Store>>,
    pub limit: Option<MinimumReleaseAge>,
    pub trust: Option<TrustCheck>,
    /// Refuse the versions of a registry that keeps no publish times.
    pub needs_times: bool,
}

/// The locked versions that don't pass, each as `name@version`.
#[derive(Debug, Default)]
pub struct LockedFindings {
    /// With the time each was published at.
    pub too_young: BTreeMap<String, String>,
    /// Without a known publish time.
    pub unknown: BTreeSet<String>,
    /// With weaker evidence than a release before it.
    pub downgraded: BTreeMap<String, TrustDowngradeDetails>,
    /// Without the evidence to compare.
    pub unjudged: BTreeSet<String>,
    /// Why, if the registry couldn't be asked for one of them.
    pub failure: Option<Error>,
    /// Passed because their registry keeps no publish times.
    pub undated: BTreeSet<String>,
    /// Passed by the package's last change alone, which a version that doesn't
    /// exist yet would pass as well. See [`LockedCheck::keep_downloaded`].
    undownloaded: Vec<(LockedVersion, PublishTime)>,
}

impl LockedFindings {
    pub fn all_pass(&self) -> bool {
        self.too_young.is_empty()
            && self.unknown.is_empty()
            && self.downgraded.is_empty()
            && self.unjudged.is_empty()
    }
}

impl LockedCheck {
    pub async fn run(self: Arc<Self>, locked: Vec<LockedVersion>) -> LockedFindings {
        let mut findings = LockedFindings::default();
        let cutoff = self.limit.as_ref().and_then(MinimumReleaseAge::cutoff);
        let mut open = BTreeMap::new();
        let mut unjudged = BTreeMap::new();
        for one in locked {
            let Ok(version) = node_semver::Version::parse(&one.version) else {
                continue;
            };
            let trust = self.trust.as_ref();
            if trust.is_some_and(|trust| !trust.exclude.excludes(one.package.name(), &one.version))
            {
                unjudged.insert(one.spec(), one.clone());
            }
            let limit = self.limit.as_ref().filter(|_| cutoff.is_some());
            if limit.is_some_and(|limit| !limit.exclude.matches(one.package.name(), &version)) {
                open.insert(one.spec(), one);
            }
        }
        // Without a limit nothing is open.
        let cutoff = cutoff.unwrap_or_default();
        let (client, cache_dir) = (&self.client, &self.cache_dir);
        let mut times = client.known_publish_times(cache_dir, open.values().map(LockedVersion::of));
        times.retain(|_, time| settles(time, &cutoff));
        open.retain(|spec, _| !times.contains_key(spec));
        let rules = self
            .trust
            .as_ref()
            .map_or("", |trust| trust.rules.kept_as());
        let specs = unjudged.values().map(LockedVersion::of);
        let trusted = client.known_trusted(cache_dir, rules, specs);
        unjudged.retain(|spec, _| !trusted.contains(spec));

        // The downloads run beside this, so what they are is settled first.
        let mut by_package: BTreeMap<RegistryPackage, Lookup> = BTreeMap::new();
        let out_of_reach: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let lookup = |package: &RegistryPackage| Lookup {
            check: self.clone(),
            out_of_reach: out_of_reach.clone(),
            cutoff: cutoff.clone(),
            package: package.clone(),
            open: Vec::new(),
            found: Vec::new(),
            undownloaded: Vec::new(),
            undated: false,
            unjudged: Vec::new(),
            passed: Vec::new(),
            downgraded: Vec::new(),
        };
        for one in open.values_mut() {
            one.linked = one.linked && self.downloads(one);
            let of_package = by_package.entry(one.package.clone());
            let of_package = of_package.or_insert_with(|| lookup(&one.package));
            of_package.open.push(one.clone());
        }
        for one in unjudged.values() {
            let of_package = by_package.entry(one.package.clone());
            let of_package = of_package.or_insert_with(|| lookup(&one.package));
            of_package.unjudged.push(one.version.clone());
        }
        let permits = Arc::new(Semaphore::new(CONCURRENCY));
        let mut lookups = JoinSet::new();
        for lookup in by_package.into_values() {
            let permits = permits.clone();
            lookups.spawn(async move {
                let _permit = permits.acquire().await;
                lookup.run().await
            });
        }
        let (mut learned, mut trusted) = (Vec::new(), Vec::new());
        while let Some(done) = lookups.join_next().await {
            let Ok((lookup, failure)) = done else {
                continue;
            };
            for (one, time) in lookup.found {
                open.remove(&one.spec());
                learned.push((one, time));
            }
            for (one, time) in lookup.undownloaded {
                open.remove(&one.spec());
                findings.undownloaded.push((one, time));
            }
            for (spec, details) in lookup.downgraded {
                unjudged.remove(&spec);
                findings.downgraded.insert(spec, details);
            }
            for (spec, for_good) in lookup.passed {
                let one = unjudged.remove(&spec);
                trusted.extend(one.filter(|_| for_good));
            }
            if lookup.undated && !self.needs_times {
                let unjudged_specs = lookup.unjudged.iter();
                let unjudged_specs = unjudged_specs.map(|one| lookup.package.at(one));
                let specs = lookup.open.iter().map(LockedVersion::spec);
                for spec in specs.chain(unjudged_specs) {
                    open.remove(&spec);
                    unjudged.remove(&spec);
                    findings.undated.insert(spec);
                }
            }
            if let Some(failure) = failure {
                findings.failure.get_or_insert(failure);
            }
        }
        client.record_publish_times(
            cache_dir,
            learned.iter().map(|(one, time)| (one.of(), time)),
        );
        client.record_trusted(cache_dir, rules, trusted.iter().map(LockedVersion::of));
        times.extend(learned.into_iter().map(|(one, time)| (one.spec(), time)));
        findings.unknown = open.into_keys().collect();
        findings.unjudged = unjudged.into_keys().collect();
        for (spec, time) in times {
            if let PublishTime::At(time) = time
                && time > cutoff
            {
                findings.too_young.insert(spec, time);
            }
        }
        findings
    }

    /// Keep the times that only a download could vouch for, once it has. One
    /// kept without it would let in a version published under that number
    /// later.
    pub fn keep_downloaded(&self, findings: &mut LockedFindings) {
        let (kept, open): (Vec<_>, Vec<_>) = std::mem::take(&mut findings.undownloaded)
            .into_iter()
            .partition(|(one, _)| self.in_store(one));
        findings.undownloaded = open;
        let kept = kept.iter().map(|(one, time)| (one.of(), time));
        self.client.record_publish_times(&self.cache_dir, kept);
    }
}

/// Whether the registry has been retried in vain, as it would be for the next package.
fn is_out_of_reach(failure: &Error) -> bool {
    match failure {
        Error::NetworkDenied(_) => true,
        Error::Http(error) => !error
            .status()
            .is_some_and(|status| status.is_client_error()),
        _ => false,
    }
}

/// Whether `time` decides the check: an upper bound does only when it passes.
fn settles(time: &PublishTime, cutoff: &str) -> bool {
    matches!(time, PublishTime::At(_)) || time.clears(cutoff)
}

/// The search for what the check needs about one package's locked versions.
struct Lookup {
    check: Arc<LockedCheck>,
    /// The registries that another lookup found [out of reach](is_out_of_reach).
    out_of_reach: Arc<Mutex<BTreeSet<String>>>,
    cutoff: String,
    package: RegistryPackage,
    /// The versions whose publish time is still looked for.
    open: Vec<LockedVersion>,
    found: Vec<(LockedVersion, PublishTime)>,
    /// See [`LockedFindings::undownloaded`].
    undownloaded: Vec<(LockedVersion, PublishTime)>,
    /// The registry keeps no publish times, so `open` has none to find and
    /// `unjudged` nothing to compare by.
    undated: bool,
    /// The versions still to compare with the releases before them.
    unjudged: Vec<String>,
    /// The ones with evidence as strong as before, as `name@version`, and
    /// whether that holds for good.
    passed: Vec<(String, bool)>,
    downgraded: Vec<(String, TrustDowngradeDetails)>,
}

impl Lookup {
    async fn run(mut self) -> (Self, Option<Error>) {
        let failure = self.search().await.err();
        if failure.as_ref().is_some_and(is_out_of_reach) {
            let registry = self.registry();
            self.out_of_reach.lock().unwrap().insert(registry);
        }
        (self, failure)
    }

    fn registry(&self) -> String {
        self.check.client.registry_url_for(&self.package)
    }

    /// Whether the registry may still answer. What this machine has is read all the
    /// same.
    fn can_ask(&self) -> bool {
        let out_of_reach = self.out_of_reach.lock().unwrap();
        !out_of_reach.contains(&self.registry())
    }

    /// Looks for the publish times through what is on this machine first, and
    /// then in pnpm 12's order. The trust check, where there is one, reads the
    /// packuments that come last in it, so it goes first.
    async fn search(&mut self) -> Result<(), Error> {
        let judged = self.judge().await;
        if self.open.is_empty() || self.undated {
            return judged;
        }
        self.read_local().await;
        judged?;
        if self.open.is_empty() || !self.can_ask() {
            return Ok(());
        }
        let check = self.check.clone();
        let client = &check.client;

        // The package's last change dates every version at once, but doesn't
        // say which versions there are: that is left to the download.
        if self.open.iter().any(|one| one.linked)
            && let Some(time) = client.last_change(&self.package).await
            && settles(&time, &self.cutoff)
        {
            let (linked, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.open)
                .into_iter()
                .partition(|one| one.linked);
            self.open = open;
            self.undownloaded = linked.into_iter().map(|one| (one, time.clone())).collect();
        }
        if self.open.is_empty() {
            return Ok(());
        }
        let abbreviated = client
            .fetch_packument_cached(&self.package, &check.abbreviated_dir())
            .await;
        match abbreviated {
            Ok(abbreviated) => self.settle_from(&abbreviated.into()),
            // The full packument may be the one that is here.
            Err(Error::Offline(_)) => {}
            Err(error) => return Err(error),
        }

        for one in std::mem::take(&mut self.open) {
            match client.attested_at(&one.package, &one.version).await {
                Some(seconds) => {
                    let time = crate::types::format_iso8601_utc(seconds);
                    self.found.push((one, PublishTime::At(time)));
                }
                None => self.open.push(one),
            }
        }
        if self.open.is_empty() {
            return Ok(());
        }
        let full = client
            .fetch_packument_with_time_cached(&self.package, &check.full_dir())
            .await?;
        let full = PublishedVersions::from(full);
        self.settle_from(&full);
        self.undated = !full.dates_all_versions();
        Ok(())
    }

    async fn judge(&mut self) -> Result<(), Error> {
        let check = self.check.clone();
        let (Some(trust), false) = (&check.trust, self.unjudged.is_empty()) else {
            return Ok(());
        };
        let (client, dir) = (&check.client, check.cache_dir.join(TRUST_HISTORY_SUBDIR));
        // One that was cached earlier can clear a version, but the registry may
        // have added to it before it refuses one.
        if let Some(cached) = client.cached_trust_history(&self.package, &dir) {
            self.judge_by(trust, &cached, false);
        }
        if self.unjudged.is_empty() || !self.can_ask() {
            return Ok(());
        }
        let history = client.fetch_trust_history_cached(&self.package, &dir, &self.unjudged);
        self.judge_by(trust, &history.await?, true);
        Ok(())
    }

    fn judge_by(&mut self, trust: &TrustCheck, history: &PackumentTrustHistory, current: bool) {
        let dates_all = (trust.undated).dates(&history.time, history.versions.keys());
        self.settle(dates_all, |one| {
            Some(PublishTime::At(history.time.get(&one.version)?.clone()))
        });
        if !dates_all {
            self.undated = current;
            return;
        }
        let at_any_age = TrustCheck {
            ignore_after: None,
            ..trust.clone()
        };
        let package = self.package.clone();
        for version in std::mem::take(&mut self.unjudged) {
            let judge =
                |check| check_no_downgrade_history(package.name(), history, &version, check);
            let spec = package.at(&version);
            match judge(trust) {
                Ok(()) => self.passed.push((spec, judge(&at_any_age).is_ok())),
                Err(TrustCheckError::Downgrade(details)) if current => {
                    self.downgraded.push((spec, details));
                }
                Err(_) => self.unjudged.push(version),
            }
        }
    }

    /// The bundled primer, then the cached packuments, which date a version for
    /// good however old they are.
    async fn read_local(&mut self) {
        let (check, package) = (self.check.clone(), self.package.clone());
        let versions: Vec<String> = self.open.iter().map(|one| one.version.clone()).collect();
        let read = move || {
            let seed = (check.client.uses_default_npm_registry_for(&package)
                && crate::primer::primer_within_ttl())
            .then(|| crate::primer::get(package.name()))
            .flatten();
            let seeded: Vec<Option<PublishTime>> = versions
                .iter()
                .map(|version| Some(PublishTime::At(seed.as_ref()?.published_at(version)?)))
                .collect();
            let cached = if seeded.iter().all(Option::is_some) {
                Vec::new()
            } else {
                [check.full_dir(), check.abbreviated_dir()]
                    .iter()
                    .filter_map(|dir| check.client.cached_published_versions(&package, dir))
                    .collect()
            };
            (seeded, cached)
        };
        let Ok((seeded, cached)) = tokio::task::spawn_blocking(read).await else {
            return;
        };
        let mut seeded = seeded.into_iter();
        self.settle(true, |_| seeded.next().flatten());
        for packument in cached {
            self.settle_from(&packument);
        }
    }

    fn settle_from(&mut self, packument: &PublishedVersions) {
        self.settle(packument.dates_all_versions(), |one| {
            packument.time_of(&one.version)
        });
    }

    /// `dates_all`: whether the source dates every version of the package. One that
    /// doesn't counts as one without dates, so a young version passes there.
    fn settle(
        &mut self,
        dates_all: bool,
        mut time_of: impl FnMut(&LockedVersion) -> Option<PublishTime>,
    ) {
        let refuses = dates_all || self.check.needs_times;
        for one in std::mem::take(&mut self.open) {
            let time = time_of(&one).filter(|time| settles(time, &self.cutoff));
            match time.filter(|time| refuses || time.clears(&self.cutoff)) {
                Some(time) => self.found.push((one, time)),
                None => self.open.push(one),
            }
        }
    }
}

impl LockedCheck {
    /// Whether linking the version downloads it from the registry's own
    /// address, and so fails when the registry doesn't have it.
    fn downloads(&self, locked: &LockedVersion) -> bool {
        let own = self.client.tarball_url(&locked.package, &locked.version);
        let recorded = locked.tarball_url.as_deref();
        recorded.is_none_or(|url| self.client.locked_tarball_url(url) == own)
            && !self.in_store(locked)
    }

    fn in_store(&self, locked: &LockedVersion) -> bool {
        let integrity = locked.integrity.as_deref();
        self.store
            .as_ref()
            .is_some_and(|store| store.has_index(locked.package.name(), &locked.version, integrity))
    }

    fn abbreviated_dir(&self) -> PathBuf {
        self.cache_dir.join(aube_store::PACKUMENT_CACHE_SUBDIR)
    }

    fn full_dir(&self) -> PathBuf {
        self.cache_dir.join(aube_store::PACKUMENT_FULL_CACHE_SUBDIR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aube_registry::config::{FetchPolicy, NpmConfig};
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const OLD: &str = "2020-01-01T00:00:00.000Z";
    const YOUNG: &str = "2999-01-01T00:00:00.000Z";

    /// What a registry says about `pkg`; it has no answer to the rest.
    #[derive(Clone, Copy, Default)]
    struct Answers {
        /// The `Last-Modified` of a `HEAD`.
        header: Option<&'static str>,
        /// The `modified` of the abbreviated packument.
        abbreviated: Option<&'static str>,
        /// The Unix time in the attestations.
        attested: Option<&'static str>,
        /// The `time` of the full packument.
        full: Option<&'static [(&'static str, &'static str)]>,
        /// Whether a trusted publisher has attested to `0.9.0`.
        signed_before: bool,
        /// Whether the manifest of `1.0.0` is gone.
        unpublished: bool,
        /// Whether it answers 503 for every other package.
        down: bool,
    }

    /// The URL of a registry with these answers, and what it has been asked for.
    async fn registry(answers: Answers) -> (String, Arc<Mutex<Vec<&'static str>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let packument = move |fields: Value| {
            let version = json!({ "name": "pkg", "version": "1.0.0",
                "dist": { "tarball": "https://example.com/pkg.tgz" } });
            let mut packument = json!({ "name": "pkg", "versions": { "1.0.0": version } });
            if answers.signed_before {
                let provenance = json!({ "predicateType": "https://slsa.dev/provenance/v1" });
                packument["versions"]["0.9.0"] = json!({ "name": "pkg", "version": "0.9.0",
                    "_npmUser": { "trustedPublisher": { "id": "github" } },
                    "dist": { "tarball": "https://example.com/pkg.tgz",
                        "attestations": { "provenance": provenance } } });
            }
            if answers.unpublished {
                let versions = packument["versions"].as_object_mut().unwrap();
                versions.shift_remove("1.0.0");
            }
            let fields = fields.as_object().unwrap().clone();
            packument.as_object_mut().unwrap().extend(fields);
            packument
        };
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = vec![0; 8192];
                let size = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]).to_lowercase();
                let (kind, body) = if request.starts_with("head") {
                    ("header", answers.header.map(|_| Value::Null))
                } else if request.contains("/-/npm/v1/attestations/pkg@1.0.0") {
                    let bundle = |time| {
                        json!({ "verificationMaterial": {
                            "tlogEntries": [{ "integratedTime": time }] } })
                    };
                    let body = |time| json!({ "attestations": [{ "bundle": bundle(time) }] });
                    ("attestations", answers.attested.map(body))
                } else if request.contains("install-v1+json") {
                    let body = |time| packument(json!({ "modified": time }));
                    ("abbreviated", answers.abbreviated.map(body))
                } else {
                    let body = |times: &[_]| {
                        let times: BTreeMap<&str, &str> = times.iter().copied().collect();
                        packument(json!({ "time": times }))
                    };
                    ("full", answers.full.map(body))
                };
                log.lock().unwrap().push(kind);
                let status = if answers.down && !request.contains("/pkg") {
                    "503 Service Unavailable"
                } else if body.is_some() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let body = match body {
                    Some(Value::Null) | None => String::new(),
                    Some(body) => body.to_string(),
                };
                let header = answers.header.filter(|_| kind == "header");
                let header = header.map_or(String::new(), |t| format!("last-modified: {t}\r\n"));
                let response = format!(
                    "HTTP/1.1 {status}\r\n{header}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, asked)
    }

    fn check(url: &str, dir: &std::path::Path) -> Arc<LockedCheck> {
        Arc::new(LockedCheck {
            client: Arc::new(RegistryClient::new(url)),
            cache_dir: dir.join("cache"),
            store: Some(Arc::new(Store::at(dir.join("store/files")))),
            limit: Some(MinimumReleaseAge {
                limit: crate::AgeLimit::Minutes(1440),
                ..Default::default()
            }),
            trust: None,
            needs_times: false,
        })
    }

    fn locked(linked: bool) -> Vec<LockedVersion> {
        vec![LockedVersion {
            package: RegistryPackage::configured("pkg"),
            version: "1.0.0".into(),
            integrity: None,
            tarball_url: None,
            linked,
        }]
    }

    /// What the check makes of `pkg@1.0.0`.
    fn verdict(findings: &LockedFindings) -> &'static str {
        let spec = "pkg@1.0.0";
        if findings.too_young.contains_key(spec) {
            "too young"
        } else if findings.downgraded.contains_key(spec) {
            "downgraded"
        } else if findings.undated.contains(spec) {
            "undated"
        } else if findings.unjudged.contains(spec) {
            "unjudged"
        } else if !findings.unknown.contains(spec) {
            "passes"
        } else if findings.failure.is_some() {
            "failed"
        } else {
            "unknown"
        }
    }

    /// Each source is asked only when the ones before it can't tell, and what
    /// one has said about a version isn't asked for again.
    #[tokio::test]
    async fn a_publish_time_comes_from_the_first_source_that_has_it_and_is_kept() {
        const LONG_AGO: &str = "Wed, 01 Jan 2020 00:00:00 GMT";
        let nothing = Answers::default();
        let changed_now = Answers {
            abbreviated: Some(YOUNG),
            ..nothing
        };
        let all = ["abbreviated", "attestations", "full"];
        for (case, answers, linked, expected, asked, kept) in [
            (
                "a version that isn't downloaded",
                Answers {
                    header: Some(LONG_AGO),
                    abbreviated: Some(OLD),
                    ..nothing
                },
                false,
                "passes",
                &all[..1],
                true,
            ),
            (
                "one whose package has changed since",
                Answers {
                    attested: Some("1577836800"),
                    ..changed_now
                },
                false,
                "passes",
                &all[..2],
                true,
            ),
            (
                "one without attestations",
                Answers {
                    full: Some(&[("1.0.0", YOUNG)]),
                    ..changed_now
                },
                false,
                "too young",
                &all[..],
                true,
            ),
            (
                "a registry that doesn't date each version",
                Answers {
                    full: Some(&[("2.0.0", OLD)]),
                    ..changed_now
                },
                false,
                "undated",
                &all[..],
                false,
            ),
            (
                "a registry that dates nothing",
                Answers {
                    full: Some(&[]),
                    ..changed_now
                },
                false,
                "undated",
                &all[..],
                false,
            ),
            (
                "a package the registry doesn't have",
                nothing,
                false,
                "failed",
                &all[..1],
                false,
            ),
            (
                "a download",
                Answers {
                    header: Some(LONG_AGO),
                    ..nothing
                },
                true,
                "passes",
                &["header"][..],
                false,
            ),
            (
                "a download, from a registry that sends no date",
                Answers {
                    abbreviated: Some(OLD),
                    ..nothing
                },
                true,
                "passes",
                &["header", "abbreviated"][..],
                true,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (url, log) = registry(answers).await;
            let check = check(&url, dir.path());
            let findings = check.clone().run(locked(linked)).await;
            assert_eq!(verdict(&findings), expected, "{case}");
            assert_eq!(*log.lock().unwrap(), asked, "{case}");

            // Without the cached packuments, so that only a kept time can answer.
            for packuments in [check.abbreviated_dir(), check.full_dir()] {
                let _ = std::fs::remove_dir_all(packuments);
            }
            log.lock().unwrap().clear();
            let again = check.run(locked(linked)).await;
            assert_eq!(verdict(&again), expected, "{case}, again");
            let quiet = log.lock().unwrap().is_empty();
            assert_eq!(quiet, kept, "{case}: whether its time was kept");
        }
    }

    /// What was published before a version doesn't change, so one that passes is
    /// compared once. A refusal, or an exemption that ends, is worked out again.
    #[tokio::test]
    async fn a_version_with_evidence_as_strong_as_before_is_compared_once() {
        const BOTH: Option<&[(&str, &str)]> = Some(&[("0.9.0", OLD), ("1.0.0", YOUNG)]);
        // Each manifest that is gone, and `minimumReleaseAgeIgnoreMissingTime: false`.
        const LAX: (bool, bool) = (false, false);
        const GONE: (bool, bool) = (true, false);
        const STRICT: (bool, bool) = (false, true);
        for (case, full, signed_before, ignore_after, (unpublished, needs_times), expected, kept) in [
            ("nothing before it", BOTH, false, None, LAX, "passes", true),
            (
                "evidence before it",
                BOTH,
                true,
                None,
                LAX,
                "downgraded",
                false,
            ),
            (
                "its manifest gone",
                BOTH,
                false,
                None,
                GONE,
                "unjudged",
                false,
            ),
            (
                "evidence before one that is old enough",
                Some(&[("0.9.0", OLD), ("1.0.0", "2021-01-01T00:00:00.000Z")][..]),
                true,
                Some(1440),
                LAX,
                "passes",
                false,
            ),
            (
                "a registry that doesn't date each version",
                Some(&[("0.9.0", OLD)][..]),
                true,
                None,
                LAX,
                "undated",
                false,
            ),
            (
                "a registry that dates nothing",
                Some(&[][..]),
                true,
                None,
                LAX,
                "undated",
                false,
            ),
            (
                "one that dates nothing and has to",
                Some(&[][..]),
                true,
                None,
                STRICT,
                "unjudged",
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (url, log) = registry(Answers {
                full,
                signed_before,
                unpublished,
                ..Default::default()
            })
            .await;
            let check = Arc::new(LockedCheck {
                client: Arc::new(RegistryClient::new(&url)),
                cache_dir: dir.path().join("cache"),
                store: None,
                limit: None,
                trust: Some(TrustCheck {
                    rules: crate::TrustRules::Pnpm11,
                    exclude: crate::PackageVersionPolicy::empty(),
                    ignore_after,
                    undated: crate::UndatedVersions::ByPackage { pass: !needs_times },
                }),
                needs_times,
            });
            for (run, asked) in [("first", true), ("second", !kept)] {
                let findings = check.clone().run(locked(false)).await;
                assert_eq!(verdict(&findings), expected, "{case}, {run} run");
                let log = std::mem::take(&mut *log.lock().unwrap());
                let expected = if asked { &["full"][..] } else { &[] };
                assert_eq!(log, expected, "{case}, {run} run");
                // Leaves only the verdict to answer.
                let _ = std::fs::remove_dir_all(check.cache_dir.join(TRUST_HISTORY_SUBDIR));
            }
        }
    }

    /// The registry dates `1.0.0`, but not the version before it.
    #[tokio::test]
    async fn a_young_version_passes_where_another_one_has_no_date() {
        let answers = Answers {
            abbreviated: Some(YOUNG),
            full: Some(&[("1.0.0", YOUNG)]),
            signed_before: true,
            ..Default::default()
        };
        for (needs_times, expected) in [(false, "undated"), (true, "too young")] {
            for has_trust in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (url, _) = registry(answers).await;
                let mut check = Arc::into_inner(check(&url, dir.path())).unwrap();
                check.needs_times = needs_times;
                check.trust = has_trust.then(|| TrustCheck {
                    rules: crate::TrustRules::Pnpm11,
                    exclude: crate::PackageVersionPolicy::empty(),
                    ignore_after: None,
                    undated: crate::UndatedVersions::ByPackage { pass: !needs_times },
                });
                let check = Arc::new(check);
                // The second run has the packuments of the first.
                for _ in 0..2 {
                    let findings = check.clone().run(locked(false)).await;
                    assert_eq!(verdict(&findings), expected, "trust: {has_trust}");
                }
            }
        }
    }

    /// What this machine has still answers for a package when the registry is out of
    /// reach for the others.
    #[tokio::test]
    async fn a_registry_out_of_reach_leaves_the_answers_that_are_here() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, log) = registry(Answers {
            abbreviated: Some(OLD),
            down: true,
            ..Default::default()
        })
        .await;
        let mut check = Arc::into_inner(check(&registry, dir.path())).unwrap();
        let config = NpmConfig {
            registry,
            ..Default::default()
        };
        let once = FetchPolicy {
            retries: 0,
            ..Default::default()
        };
        check.client = Arc::new(RegistryClient::from_config_with_policy(config, once));
        let cache = check.abbreviated_dir();
        let pkg = RegistryPackage::configured("pkg");
        let known = check.client.fetch_packument_cached(&pkg, &cache).await;
        known.unwrap();

        let mut all = locked(false);
        let known = all[0].clone();
        all.extend((0..200).map(|number| LockedVersion {
            package: RegistryPackage::configured(format!("a{number}")),
            ..known.clone()
        }));
        let findings = Arc::new(check).run(all).await;
        assert!(findings.failure.is_some());
        assert!(!findings.unknown.contains("pkg@1.0.0"));
        assert_eq!(findings.unknown.len(), 200);
        assert!(log.lock().unwrap().len() <= CONCURRENCY + 1);
    }

    /// A `HEAD` dates a version that doesn't exist too, so its date is kept only
    /// for one that the store has got.
    #[tokio::test]
    async fn a_date_from_a_header_is_kept_once_the_version_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let (url, log) = registry(Answers {
            header: Some("Wed, 01 Jan 2020 00:00:00 GMT"),
            ..Default::default()
        })
        .await;
        let check = check(&url, dir.path());
        let mut findings = check.clone().run(locked(true)).await;
        check.keep_downloaded(&mut findings);
        let mut findings = check.clone().run(locked(true)).await;
        assert_eq!(*log.lock().unwrap(), ["header", "header"]);

        let store = check.store.as_ref().unwrap();
        store
            .save_index("pkg", "1.0.0", None, &Default::default())
            .unwrap();
        check.keep_downloaded(&mut findings);
        let findings = check.clone().run(locked(true)).await;
        assert_eq!(verdict(&findings), "passes");
        assert_eq!(log.lock().unwrap().len(), 2, "its date must be kept");
    }
}
