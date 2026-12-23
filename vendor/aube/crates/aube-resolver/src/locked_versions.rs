//! Checks the versions a lockfile holds against `minimumReleaseAge`. Another
//! run picked them, perhaps under another limit or under none.

use crate::MinimumReleaseAge;
use aube_registry::Error;
use aube_registry::client::{PublishTime, PublishedVersions, RegistryClient};
use aube_store::Store;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Packages asked about at a time, as in pnpm.
const CONCURRENCY: usize = 64;

/// A registry version that a lockfile holds.
#[derive(Clone, Debug)]
pub struct LockedVersion {
    pub name: String,
    pub version: String,
    pub integrity: Option<String>,
    /// Where the lockfile downloads it from, if it says.
    pub tarball_url: Option<String>,
    /// Whether this install links it, and so downloads it if it has to.
    pub linked: bool,
}

impl LockedVersion {
    pub fn spec(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

pub struct LockedCheck {
    pub client: Arc<RegistryClient>,
    /// Where the publish times are kept, and the packuments below it.
    pub cache_dir: PathBuf,
    /// The store this install downloads into, `None` when it links nothing.
    pub store: Option<Arc<Store>>,
    pub limit: MinimumReleaseAge,
}

/// The locked versions that don't pass, each as `name@version`.
#[derive(Debug, Default)]
pub struct LockedFindings {
    /// With the time each was published at.
    pub too_young: BTreeMap<String, String>,
    /// Without a known publish time.
    pub unknown: BTreeSet<String>,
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
        self.too_young.is_empty() && self.unknown.is_empty()
    }
}

impl LockedCheck {
    pub async fn run(self: Arc<Self>, locked: Vec<LockedVersion>) -> LockedFindings {
        let mut findings = LockedFindings::default();
        let Some(cutoff) = self.limit.cutoff() else {
            return findings;
        };

        let mut open: BTreeMap<String, LockedVersion> = locked
            .into_iter()
            .filter(|one| {
                node_semver::Version::parse(&one.version)
                    .is_ok_and(|version| !self.limit.exclude.matches(&one.name, &version))
            })
            .map(|one| (one.spec(), one))
            .collect();
        let mut times = self
            .client
            .known_publish_times(&self.cache_dir, &open.keys().cloned().collect());
        times.retain(|_, time| settles(time, &cutoff));
        open.retain(|spec, _| !times.contains_key(spec));

        // The downloads run beside this, so what they are is settled first.
        let mut by_name: BTreeMap<String, Vec<LockedVersion>> = BTreeMap::new();
        for one in open.values_mut() {
            one.linked = one.linked && self.downloads(one);
            by_name
                .entry(one.name.clone())
                .or_default()
                .push(one.clone());
        }
        let permits = Arc::new(Semaphore::new(CONCURRENCY));
        let mut lookups = JoinSet::new();
        for (name, open) in by_name {
            let permits = permits.clone();
            let lookup = Lookup {
                check: self.clone(),
                cutoff: cutoff.clone(),
                name,
                open,
                found: Vec::new(),
                undownloaded: Vec::new(),
                undated: false,
            };
            lookups.spawn(async move {
                let _permit = permits.acquire().await;
                lookup.run().await
            });
        }
        let mut learned = Vec::new();
        while let Some(done) = lookups.join_next().await {
            let Ok((lookup, failure)) = done else {
                continue;
            };
            for (one, time) in lookup.found {
                open.remove(&one.spec());
                learned.push((one.spec(), time));
            }
            for (one, time) in lookup.undownloaded {
                open.remove(&one.spec());
                findings.undownloaded.push((one, time));
            }
            if lookup.undated {
                for spec in lookup.open.iter().map(LockedVersion::spec) {
                    open.remove(&spec);
                    findings.undated.insert(spec);
                }
            }
            if let Some(failure) = failure {
                let out_of_reach = out_of_reach(&failure);
                findings.failure.get_or_insert(failure);
                if out_of_reach {
                    break;
                }
            }
        }
        self.client.record_publish_times(&self.cache_dir, &learned);
        times.extend(learned);
        findings.unknown = open.into_keys().collect();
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
        let kept: Vec<_> = kept
            .into_iter()
            .map(|(one, time)| (one.spec(), time))
            .collect();
        self.client.record_publish_times(&self.cache_dir, &kept);
    }
}

/// Whether the registry has been retried in vain, as the others would be.
fn out_of_reach(failure: &Error) -> bool {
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

/// The search for the publish times of one package's locked versions, through
/// what is on this machine first, and then in pnpm 12's order.
struct Lookup {
    check: Arc<LockedCheck>,
    cutoff: String,
    name: String,
    /// The versions still looked for.
    open: Vec<LockedVersion>,
    found: Vec<(LockedVersion, PublishTime)>,
    /// See [`LockedFindings::undownloaded`].
    undownloaded: Vec<(LockedVersion, PublishTime)>,
    /// The registry keeps no publish times, so `open` has none to find.
    undated: bool,
}

impl Lookup {
    async fn run(mut self) -> (Self, Option<Error>) {
        let failure = self.search().await.err();
        (self, failure)
    }

    async fn search(&mut self) -> Result<(), Error> {
        self.read_local().await;
        if self.open.is_empty() {
            return Ok(());
        }
        let check = self.check.clone();
        let client = &check.client;

        // The package's last change dates every version at once, but doesn't
        // say which versions there are: that is left to the download.
        if self.open.iter().any(|one| one.linked)
            && let Some(time) = client.last_change(&self.name).await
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
            .fetch_packument_cached(&self.name, &check.abbreviated_dir())
            .await?;
        self.settle_from(&abbreviated.into());

        for one in std::mem::take(&mut self.open) {
            match client.attested_at(&one.name, &one.version).await {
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
            .fetch_packument_with_time_cached(&self.name, &check.full_dir())
            .await?;
        let full = PublishedVersions::from(full);
        self.settle_from(&full);
        self.undated = !full.dates_versions();
        Ok(())
    }

    /// The bundled primer, then the cached packuments, which date a version for
    /// good however old they are.
    async fn read_local(&mut self) {
        let (check, name) = (self.check.clone(), self.name.clone());
        let versions: Vec<String> = self.open.iter().map(|one| one.version.clone()).collect();
        let read = move || {
            let seed = (check.client.uses_default_npm_registry_for(&name)
                && crate::primer::primer_within_ttl())
            .then(|| crate::primer::get(&name))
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
                    .filter_map(|dir| check.client.cached_published_versions(&name, dir))
                    .collect()
            };
            (seeded, cached)
        };
        let Ok((seeded, cached)) = tokio::task::spawn_blocking(read).await else {
            return;
        };
        let mut seeded = seeded.into_iter();
        self.settle(|_| seeded.next().flatten());
        for packument in cached {
            self.settle_from(&packument);
        }
    }

    fn settle_from(&mut self, packument: &PublishedVersions) {
        self.settle(|one| packument.time_of(&one.version));
    }

    fn settle(&mut self, mut time_of: impl FnMut(&LockedVersion) -> Option<PublishTime>) {
        for one in std::mem::take(&mut self.open) {
            match time_of(&one).filter(|time| settles(time, &self.cutoff)) {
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
        let own = self.client.tarball_url(&locked.name, &locked.version);
        locked.tarball_url.as_ref().is_none_or(|url| *url == own) && !self.in_store(locked)
    }

    fn in_store(&self, locked: &LockedVersion) -> bool {
        let integrity = locked.integrity.as_deref();
        self.store
            .as_ref()
            .is_some_and(|store| store.has_index(&locked.name, &locked.version, integrity))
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
    use serde_json::{Value, json};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const OLD: &str = "2020-01-01T00:00:00.000Z";
    const YOUNG: &str = "2999-01-01T00:00:00.000Z";

    /// What a registry says about `pkg`; it answers 404 to the rest.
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
                let status = if body.is_some() {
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
            limit: MinimumReleaseAge {
                minutes: 1440,
                ..Default::default()
            },
        })
    }

    fn locked(linked: bool) -> Vec<LockedVersion> {
        vec![LockedVersion {
            name: "pkg".into(),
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
        } else if findings.undated.contains(spec) {
            "undated"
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
                "one that the registry alone doesn't date",
                Answers {
                    full: Some(&[("2.0.0", OLD)]),
                    ..changed_now
                },
                false,
                "unknown",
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
