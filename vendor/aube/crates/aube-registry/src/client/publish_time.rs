//! When the versions in a lockfile were published, for a check of their age,
//! and what a machine has learned about them for good.
//!
//! A publish time never changes, and neither does what came before it. So a
//! machine asks once for each: [`PUBLISH_TIMES_SUBDIR`] and
//! [`TRUSTED_VERSIONS_SUBDIR`] hold a file per registry with a line per version.

use super::RegistryClient;
use super::body::check_body_cap;
use super::cache::{packument_cache_path, registry_origin_segment};
use super::parse_full_response;
use crate::{NetworkMode, Packument, RegistryPackage};
use reqwest::{Method, header::LAST_MODIFIED};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};

const PUBLISH_TIMES_SUBDIR: &str = "publish-times-v1";
const TRUSTED_VERSIONS_SUBDIR: &str = "trusted-versions-v1";

/// What [`TRUSTED_VERSIONS_SUBDIR`] says of a version. A check that counts
/// evidence in another way needs another word for it.
const NO_DOWNGRADE: &str = "no-downgrade";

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

    /// See [`crate::dates_all_versions`].
    pub fn dates_all_versions(&self) -> bool {
        crate::dates_all_versions(&self.time, self.versions.keys())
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

/// One version of a package.
type VersionOf<'a> = (&'a RegistryPackage, &'a str);

impl RegistryClient {
    /// The times this machine has learned for `versions`, by
    /// [`RegistryPackage::at`].
    pub fn known_publish_times<'a>(
        &self,
        cache_dir: &Path,
        versions: impl IntoIterator<Item = VersionOf<'a>>,
    ) -> HashMap<String, PublishTime> {
        let kept = self.read_kept(cache_dir, PUBLISH_TIMES_SUBDIR, versions);
        let times = kept.into_iter().map(|((package, version), time)| {
            let time = match time.strip_prefix('<') {
                Some(time) => PublishTime::By(time.to_string()),
                None => PublishTime::At(time),
            };
            (package.at(version), time)
        });
        times.collect()
    }

    /// Keep `times` for [`Self::known_publish_times`].
    pub fn record_publish_times<'a>(
        &self,
        cache_dir: &Path,
        times: impl IntoIterator<Item = (VersionOf<'a>, &'a PublishTime)>,
    ) {
        let facts = times.into_iter().map(|(version, time)| {
            let (bound, time) = match time {
                PublishTime::At(time) => ("", time),
                PublishTime::By(time) => ("<", time),
            };
            (version, format!("{bound}{time}"))
        });
        self.keep(cache_dir, PUBLISH_TIMES_SUBDIR, facts);
    }

    /// Which of `versions` this machine has found to carry evidence at least as
    /// strong as every release before them, by [`RegistryPackage::at`].
    pub fn known_trusted<'a>(
        &self,
        cache_dir: &Path,
        versions: impl IntoIterator<Item = VersionOf<'a>>,
    ) -> BTreeSet<String> {
        let kept = self.read_kept(cache_dir, TRUSTED_VERSIONS_SUBDIR, versions);
        kept.into_iter()
            .filter(|(_, fact)| fact == NO_DOWNGRADE)
            .map(|((package, version), _)| package.at(version))
            .collect()
    }

    /// Keep `versions` for [`Self::known_trusted`].
    pub fn record_trusted<'a>(
        &self,
        cache_dir: &Path,
        versions: impl IntoIterator<Item = VersionOf<'a>>,
    ) {
        let facts = versions.into_iter();
        let facts = facts.map(|version| (version, NO_DOWNGRADE.to_string()));
        self.keep(cache_dir, TRUSTED_VERSIONS_SUBDIR, facts);
    }

    /// What is kept on `versions`, the newest of several lines last.
    fn read_kept<'a>(
        &self,
        cache_dir: &Path,
        subdir: &str,
        versions: impl IntoIterator<Item = VersionOf<'a>>,
    ) -> Vec<(VersionOf<'a>, String)> {
        let mut wanted: BTreeMap<PathBuf, BTreeMap<String, VersionOf<'a>>> = BTreeMap::new();
        for (package, version) in versions {
            let file = self.kept_file(cache_dir, subdir, package);
            let line = kept_as((package, version));
            wanted
                .entry(file)
                .or_default()
                .insert(line, (package, version));
        }
        let mut kept = Vec::new();
        for (file, versions) in wanted {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let facts = text.split_inclusive('\n').filter_map(kept_line);
            kept.extend(
                facts.filter_map(|(line, fact)| Some((*versions.get(line)?, fact.to_string()))),
            );
        }
        kept
    }

    /// Installs append to the same file, each with one write.
    fn keep<'a>(
        &self,
        cache_dir: &Path,
        subdir: &str,
        facts: impl Iterator<Item = (VersionOf<'a>, String)>,
    ) {
        let mut lines: BTreeMap<PathBuf, String> = BTreeMap::new();
        for (version, fact) in facts {
            let text = lines.entry(self.kept_file(cache_dir, subdir, version.0));
            let line = format!("{}\t{fact}\n", kept_as(version));
            text.or_default().push_str(&line);
        }
        for (file, text) in lines {
            let append = || {
                std::fs::create_dir_all(file.parent().unwrap_or(cache_dir))?;
                let mut options = std::fs::OpenOptions::new();
                let mut file = options.create(true).append(true).open(&file)?;
                file.write_all(text.as_bytes())
            };
            if let Err(e) = append() {
                tracing::debug!("failed to write {}: {e}", file.display());
            }
        }
    }

    fn kept_file(&self, cache_dir: &Path, subdir: &str, package: &RegistryPackage) -> PathBuf {
        cache_dir
            .join(subdir)
            .join(registry_origin_segment(&self.registry_url_for(package)))
    }

    /// What the packument of `name` cached in `packument_dir` says, however old
    /// that is.
    pub fn cached_published_versions(
        &self,
        package: &RegistryPackage,
        packument_dir: &Path,
    ) -> Option<PublishedVersions> {
        let name = package.name();
        #[derive(Deserialize)]
        struct Cached {
            packument: PublishedVersions,
        }
        let path = packument_cache_path(packument_dir, name, &self.registry_url_for(package))?;
        let cached: Cached = sonic_rs::from_slice(&std::fs::read(path).ok()?).ok()?;
        Some(cached.packument)
    }

    /// When the package `name` last changed, from the headers of its packument.
    /// `None` when the registry doesn't say.
    pub async fn last_change(&self, package: &RegistryPackage) -> Option<PublishTime> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return None;
        }
        let (url, registry_url) = self.packument_url(package);
        let request = self.authed_request_for_package(Method::HEAD, &url, &registry_url, name);
        let response = request.send().await.ok()?.error_for_status().ok()?;
        let date = response.headers().get(LAST_MODIFIED)?.to_str().ok()?;
        instant_after_http_date(date).map(PublishTime::By)
    }

    /// The Unix time at which the registry's attestations of a version entered
    /// the transparency log, which is seconds after it was published. The time
    /// is taken on the registry's word, like the ones in a packument.
    pub async fn attested_at(&self, package: &RegistryPackage, version: &str) -> Option<u64> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return None;
        }
        let registry_url = self.registry_url_for(package);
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

/// The file is the registry's, so its lines leave out what a project calls it.
fn kept_as((package, version): VersionOf<'_>) -> String {
    format!("{}@{version}", package.name())
}

/// The version and the fact in a line of a kept file. One that another process
/// hasn't finished has no line end, or runs into the next.
fn kept_line(line: &str) -> Option<(&str, &str)> {
    let (spec, fact) = line.strip_suffix('\n')?.split_once('\t')?;
    (!fact.contains('\t')).then_some((spec, fact))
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
        let packages = ["@a/b", "c", "d", "e"].map(RegistryPackage::configured);
        let [ab, c, d, e] = &packages;
        client.record_publish_times(dir.path(), [((ab, "1.0.0"), &at), ((c, "2.0.0"), &by)]);
        // Another process stopped in the middle of its lines.
        let file = client.kept_file(dir.path(), PUBLISH_TIMES_SUBDIR, c);
        let kept = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{kept}d@1.0.0\t2020-01")).unwrap();
        client.record_publish_times(dir.path(), [((e, "1.0.0"), &at)]);

        let versions = [
            (ab, "1.0.0"),
            (c, "2.0.0"),
            (c, "2.0.1"),
            (d, "1.0.0"),
            (e, "1.0.0"),
        ];
        let known = client.known_publish_times(dir.path(), versions);
        let expected = [("@a/b@1.0.0".to_string(), at), ("c@2.0.0".to_string(), by)];
        assert_eq!(known, HashMap::from(expected));
        let other = RegistryClient::new("https://two.example/");
        assert!(other.known_publish_times(dir.path(), versions).is_empty());
    }
}
