//! When the versions in a lockfile were published, for a check of their age.
//!
//! A publish time never changes, so a machine asks for each one once: the
//! times it has learned are kept in [`PUBLISH_TIMES_SUBDIR`], a file per
//! registry with a line per version.

use super::RegistryClient;
use super::body::check_body_cap;
use super::cache::{packument_cache_path, registry_origin_segment};
use super::parse_full_response;
use crate::{NetworkMode, Packument};
use reqwest::{Method, header::LAST_MODIFIED};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};

const PUBLISH_TIMES_SUBDIR: &str = "publish-times-v1";

/// An instant in the registry's spelling, `2020-01-31T12:00:00.000Z`, so that
/// two of them compare as strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishTime {
    At(String),
    /// Then or earlier: the package's last change, from a source that dates
    /// nothing else.
    By(String),
}

impl PublishTime {
    /// Whether the version is known to be as old as `cutoff`. A [`Self::By`]
    /// that is later proves nothing either way.
    pub fn clears(&self, cutoff: &str) -> bool {
        let (Self::At(time) | Self::By(time)) = self;
        time.as_str() <= cutoff
    }
}

/// What a packument says about when its versions were published.
#[derive(Debug, Default, Deserialize)]
pub struct PublishedVersions {
    #[serde(default, deserialize_with = "crate::tolerant_string")]
    modified: Option<String>,
    #[serde(default, deserialize_with = "crate::non_string_tolerant_map")]
    time: BTreeMap<String, String>,
    #[serde(default)]
    versions: BTreeMap<String, IgnoredAny>,
}

impl PublishedVersions {
    pub fn time_of(&self, version: &str) -> Option<PublishTime> {
        if let Some(time) = self.time.get(version) {
            return Some(PublishTime::At(time.clone()));
        }
        let modified = self.modified.as_ref().or(self.time.get("modified"))?;
        self.versions
            .contains_key(version)
            .then(|| PublishTime::By(modified.clone()))
    }

    /// False for a registry that keeps no publish times.
    pub fn dates_versions(&self) -> bool {
        crate::dates_versions(&self.time)
    }
}

impl From<Packument> for PublishedVersions {
    fn from(packument: Packument) -> Self {
        Self {
            modified: packument.modified,
            time: packument.time,
            versions: packument
                .versions
                .into_keys()
                .map(|version| (version, IgnoredAny))
                .collect(),
        }
    }
}

impl RegistryClient {
    /// The times this machine has learned for `specs` (`name@version`).
    pub fn known_publish_times(
        &self,
        cache_dir: &Path,
        specs: &BTreeSet<String>,
    ) -> HashMap<String, PublishTime> {
        let mut wanted: BTreeMap<PathBuf, BTreeSet<&str>> = BTreeMap::new();
        for spec in specs {
            let file = self.publish_times_file(cache_dir, spec);
            wanted.entry(file).or_default().insert(spec);
        }
        let mut known = HashMap::new();
        for (file, specs) in wanted {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let times = text.split_inclusive('\n').filter_map(publish_time_line);
            for (spec, time) in times.filter(|(spec, _)| specs.contains(spec)) {
                known.insert(spec.to_string(), time);
            }
        }
        known
    }

    /// Keep `times` for [`Self::known_publish_times`]. Installs append to the
    /// same file, each with one write.
    pub fn record_publish_times(&self, cache_dir: &Path, times: &[(String, PublishTime)]) {
        let mut lines: BTreeMap<PathBuf, String> = BTreeMap::new();
        for (spec, time) in times {
            let (bound, time) = match time {
                PublishTime::At(time) => ("", time),
                PublishTime::By(time) => ("<", time),
            };
            let file = self.publish_times_file(cache_dir, spec);
            let text = lines.entry(file).or_default();
            text.push_str(&format!("{spec}\t{bound}{time}\n"));
        }
        for (file, text) in lines {
            let append = || {
                std::fs::create_dir_all(file.parent().unwrap_or(cache_dir))?;
                let mut options = std::fs::OpenOptions::new();
                let mut file = options.create(true).append(true).open(&file)?;
                file.write_all(text.as_bytes())
            };
            if let Err(e) = append() {
                tracing::debug!("failed to keep publish times in {}: {e}", file.display());
            }
        }
    }

    fn publish_times_file(&self, cache_dir: &Path, spec: &str) -> PathBuf {
        let name = spec.rsplit_once('@').map_or(spec, |(name, _)| name);
        cache_dir
            .join(PUBLISH_TIMES_SUBDIR)
            .join(registry_origin_segment(&self.registry_url_for(name)))
    }

    /// What the packument of `name` cached in `packument_dir` says, however old
    /// that is.
    pub fn cached_published_versions(
        &self,
        name: &str,
        packument_dir: &Path,
    ) -> Option<PublishedVersions> {
        #[derive(Deserialize)]
        struct Cached {
            packument: PublishedVersions,
        }
        let path = packument_cache_path(packument_dir, name, &self.registry_url_for(name))?;
        let cached: Cached = sonic_rs::from_slice(&std::fs::read(path).ok()?).ok()?;
        Some(cached.packument)
    }

    /// When the package `name` last changed, from the headers of its packument.
    /// `None` when the registry doesn't say.
    pub async fn last_change(&self, name: &str) -> Option<PublishTime> {
        if self.network_mode == NetworkMode::Offline {
            return None;
        }
        let (url, registry_url) = self.packument_url(name);
        let request = self.authed_request_for_package(Method::HEAD, &url, &registry_url, name);
        let response = request.send().await.ok()?.error_for_status().ok()?;
        let date = response.headers().get(LAST_MODIFIED)?.to_str().ok()?;
        instant_after_http_date(date).map(PublishTime::By)
    }

    /// The Unix time at which the registry's attestations of a version entered
    /// the transparency log, which is seconds after it was published. The time
    /// is taken on the registry's word, like the ones in a packument.
    pub async fn attested_at(&self, name: &str, version: &str) -> Option<u64> {
        if self.network_mode == NetworkMode::Offline {
            return None;
        }
        let registry_url = self.registry_url_for(name);
        let registry = registry_url.trim_end_matches('/');
        let url = format!("{registry}/-/npm/v1/attestations/{name}@{version}");
        let request = self.authed_get_for_package(&url, &registry_url, name);
        let response = request.send().await.ok()?.error_for_status().ok()?;
        let label = format!("attestations of {name}");
        check_body_cap(&response, self.fetch_policy.packument_max_bytes, &label).ok()?;
        let body: serde_json::Value = parse_full_response(response, &label).await.ok()?;
        body["attestations"]
            .as_array()?
            .iter()
            .filter_map(|one| one["bundle"]["verificationMaterial"]["tlogEntries"].as_array())
            .flatten()
            .map(|entry| &entry["integratedTime"])
            .filter_map(|time| time.as_u64().or_else(|| time.as_str()?.parse().ok()))
            .filter(|seconds| *seconds > 0)
            .min()
    }
}

/// A line of the kept times. One that another process hasn't finished has no
/// line end, or runs into the next.
fn publish_time_line(line: &str) -> Option<(&str, PublishTime)> {
    let (spec, time) = line.strip_suffix('\n')?.split_once('\t')?;
    if time.contains('\t') {
        return None;
    }
    let time = match time.strip_prefix('<') {
        Some(time) => PublishTime::By(time.to_string()),
        None => PublishTime::At(time.to_string()),
    };
    Some((spec, time))
}

/// `Fri, 31 Jan 2020 12:00:00 GMT` as `2020-01-31T12:00:00.999Z`: the header
/// drops the fraction of the second.
fn instant_after_http_date(date: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = date.split(' ').collect();
    let [_, day, month, year, time, "GMT"] = parts[..] else {
        return None;
    };
    let month = MONTHS.iter().position(|name| *name == month)? + 1;
    let digits = |text: &str, len| text.len() == len && text.bytes().all(|b| b.is_ascii_digit());
    let clock = time.split(':').filter(|part| digits(part, 2)).count() == 3 && time.len() == 8;
    (digits(day, 2) && digits(year, 4) && clock)
        .then(|| format!("{year}-{month:02}-{day}T{time}.999Z"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_http_date_becomes_the_end_of_its_second() {
        let of = instant_after_http_date;
        assert_eq!(
            of("Fri, 31 Jan 2020 12:00:00 GMT").as_deref(),
            Some("2020-01-31T12:00:00.999Z")
        );
        assert_eq!(of("Friday, 31-Jan-20 12:00:00 GMT"), None);
        assert_eq!(of("Fri, 31 Jan 2020 12:00 GMT"), None);
    }

    #[test]
    fn kept_times_are_read_back_for_their_own_registry() {
        let dir = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://one.example/");
        let at = PublishTime::At("2020-01-31T12:00:00.000Z".into());
        let by = PublishTime::By("2021-01-31T12:00:00.999Z".into());
        let times = [
            ("@a/b@1.0.0".to_string(), at.clone()),
            ("c@2.0.0".to_string(), by.clone()),
        ];
        client.record_publish_times(dir.path(), &times);
        // Another process stopped in the middle of its lines.
        let file = client.publish_times_file(dir.path(), "c@2.0.0");
        let kept = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{kept}d@1.0.0\t2020-01")).unwrap();
        let late = [("e@1.0.0".to_string(), at.clone())];
        client.record_publish_times(dir.path(), &late);

        let specs = ["@a/b@1.0.0", "c@2.0.0", "c@2.0.1", "d@1.0.0", "e@1.0.0"];
        let specs = specs.map(String::from).into_iter().collect();
        let known = client.known_publish_times(dir.path(), &specs);
        assert_eq!(known, HashMap::from(times));
        let other = RegistryClient::new("https://two.example/");
        assert!(other.known_publish_times(dir.path(), &specs).is_empty());
    }
}
