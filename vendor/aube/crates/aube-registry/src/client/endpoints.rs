use super::body::{check_body_cap, read_body_capped, retry_after_from};
use super::cache::packument_full_cache_path;
use super::retry_policy::{RetryCause, RetryPolicy};
use super::{
    AUDIT_BODY_CAP, PACKUMENT_FULL_ACCEPT, RegistryClient, check_dist_tag_status,
    dist_tag_root_url, dist_tag_url, forbidden_with_body, map_dist_tag_error, parse_full_response,
    parse_full_response_seed,
};
use crate::{Error, NetworkMode, RegistryPackage};
use serde::Deserialize;
use std::borrow::Cow;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSearchResult {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
}

#[derive(Deserialize)]
struct PackageSearchResponse {
    #[serde(default)]
    objects: Vec<PackageSearchObject>,
}

#[derive(Deserialize)]
struct PackageSearchObject {
    package: PackageSearchPackage,
}

#[derive(Deserialize)]
struct PackageSearchPackage {
    name: String,
    #[serde(default)]
    version: String,
    description: Option<String>,
}

impl RegistryClient {
    /// Search package names using npm's lightweight `/-/v1/search` endpoint.
    ///
    /// Scoped queries use their configured registry and scope-specific auth,
    /// so private package completion follows the same `.npmrc` routing as
    /// packument fetches.
    ///
    /// This intentionally bypasses the normal metadata retry loop: callers use
    /// it for interactive completion, where returning no candidates promptly is
    /// better than delaying the shell while retries back off.
    pub async fn search_packages(
        &self,
        query: &str,
        limit: usize,
        timeout: std::time::Duration,
    ) -> Result<Vec<PackageSearchResult>, Error> {
        let routing_name = if query.starts_with('@') && !query.contains('/') {
            Cow::Owned(format!("{query}/"))
        } else {
            Cow::Borrowed(query)
        };
        let registry_url = self.config.registry_for(&routing_name);
        let mut url = reqwest::Url::parse(&format!(
            "{}/-/v1/search",
            registry_url.trim_end_matches('/')
        ))
        .map_err(|error| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, error)))?;
        url.query_pairs_mut()
            .append_pair("text", query)
            .append_pair("size", &limit.clamp(1, 250).to_string());
        let response = self
            .authed_for_package(
                self.http_for_package(registry_url, &routing_name).get(url),
                registry_url,
                &routing_name,
            )
            .timeout(timeout)
            .header("Accept", "application/json")
            .send()
            .await?
            .error_for_status()?;
        let bytes = read_body_capped(response, 2 << 20, "package search").await?;
        let body: PackageSearchResponse = serde_json::from_slice(&bytes)
            .map_err(|error| Error::Io(std::io::Error::other(error)))?;
        Ok(body
            .objects
            .into_iter()
            .map(|entry| PackageSearchResult {
                name: entry.package.name,
                version: entry.package.version,
                description: entry.package.description,
            })
            .collect())
    }

    pub async fn fetch_advisories_bulk(
        &self,
        pkg_versions: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<serde_json::Value, Error> {
        // The bulk endpoint lives on the default registry; scoped registries
        // don't all implement it, so we always post to the top-level one.
        let registry_url = &self.config.registry;
        let url = format!(
            "{}/-/npm/v1/security/advisories/bulk",
            registry_url.trim_end_matches('/')
        );

        let body = serde_json::to_vec(pkg_versions)
            .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;

        let request = self
            .authed(self.http_for(registry_url).post(&url), registry_url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body);
        let resp = self.send_retried(request).await?;

        // Some registries (Verdaccio, private mirrors) don't implement the
        // bulk advisory endpoint and return 404. Treat that as "no advisories"
        // — the alternative is making every air-gapped setup pass
        // `--ignore-registry-errors`, which is noisy.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(serde_json::Value::Object(serde_json::Map::new()));
        }

        let resp = resp.error_for_status()?;
        check_body_cap(&resp, AUDIT_BODY_CAP, "bulk advisories")?;
        let json: serde_json::Value = resp.json().await?;
        Ok(json)
    }

    /// Fetch a single VersionMetadata via the per-version registry
    /// endpoint `{registry}/{name}/{version}`. Returns ~1-4 KiB JSON
    /// vs the full packument's 100 KiB-2 MiB, or tens of MiB with publish
    /// times. Not every registry has the endpoint, and a caller that has
    /// another way takes it if [`Error::may_lack_version_documents`].
    ///
    /// Only a registry that has too much to do is asked again. After the last
    /// retry it is asked for no other version's document either, since a caller
    /// can do without one.
    pub async fn fetch_single_version_metadata(
        &self,
        package: &RegistryPackage,
        version: &str,
    ) -> Result<crate::VersionMetadata, Error> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!(
                "version metadata for {name}@{version}"
            )));
        }
        let (packument_url, registry_url) = self.packument_url(package);
        let url = format!("{packument_url}/{version}");
        let label = format!("version metadata {name}@{version}");
        let _in_flight = crate::slow_metadata::begin(&label, self.fetch_policy.warn_timeout_ms);
        let retry = RetryPolicy::new(&self.fetch_policy, &label);
        let busy = || self.busy_registries.lock().expect("no holder panics");
        let mut attempt = 0;
        let resp = loop {
            if busy().contains(&registry_url) {
                return Err(Error::Busy(format!("{name}@{version}")));
            }
            let resp = self
                .authed_get_for_package(&url, &registry_url, name)
                .header("Accept", "application/json")
                .send()
                .await?;
            let status = resp.status();
            if !crate::is_backpressure(status) {
                break resp;
            }
            if attempt + 1 >= retry.max_attempts() {
                busy().insert(registry_url);
                break resp;
            }
            let wait = retry_after_from(&resp)
                .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
            let cause = RetryCause::Status(status.as_u16());
            retry.warn_retry(cause, &format_args!("HTTP {status}"), attempt, wait);
            drop(resp);
            tokio::time::sleep(wait).await;
            attempt += 1;
        };
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound(format!("{name}@{version}")));
        }
        let resp = resp.error_for_status()?;
        check_body_cap(
            &resp,
            self.fetch_policy.packument_max_bytes,
            "version-metadata",
        )?;
        parse_full_response(resp, &label).await
    }

    /// Fetch one exact release plus compact publish-time/trust history from a
    /// single full-packument response. Historical dependency and distribution
    /// metadata is discarded during deserialization.
    pub async fn fetch_exact_version_packument(
        &self,
        package: &RegistryPackage,
        version: &str,
    ) -> Result<crate::ExactVersionPackument, Error> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("trust history for {name}")));
        }
        let (url, registry_url) = self.packument_url(package);
        let resp = self
            .send_metadata_with_retry(&format!("trust history {name}"), || {
                self.authed_get_for_package(&url, &registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT)
            })
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound(name.to_string()));
        }
        let resp = resp.error_for_status()?;
        check_body_cap(
            &resp,
            self.fetch_policy.packument_max_bytes,
            "packument-trust-history",
        )?;
        parse_full_response_seed(resp, crate::ExactVersionPackumentSeed { version }).await
    }

    /// Fetch the *full* (non-corgi) packument as raw JSON, bypassing the
    /// on-disk cache entirely. Used by mutating commands like `deprecate`
    /// that need a fresh read-modify-write against the authoritative copy
    /// on the registry — a stale cached document would roll back other
    /// publishers' changes on the subsequent PUT.
    pub async fn fetch_packument_json_fresh(
        &self,
        package: &RegistryPackage,
    ) -> Result<serde_json::Value, Error> {
        let name = package.name();
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }
        let (url, registry_url) = self.packument_url(package);
        let resp = self
            .send_metadata_with_retry(&format!("packument {name}"), || {
                self.authed_get_for_package(&url, &registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT)
            })
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound(name.to_string()));
        }
        let resp = resp.error_for_status()?;
        check_body_cap(&resp, self.fetch_policy.packument_max_bytes, "packument")?;
        let value: serde_json::Value = resp.json().await?;
        Ok(value)
    }

    /// PUT a full packument back to the registry. Used by `deprecate` /
    /// `undeprecate`. Honors `--otp` via the `npm-otp` header.
    ///
    /// Returns the registry's raw response body as `serde_json::Value`
    /// (npm responds with `{ok: true, id, rev}` on success). On HTTP
    /// failure the body is included in the error so 401/403/409 messages
    /// make it to the user.
    pub async fn put_packument(
        &self,
        name: &str,
        body: &serde_json::Value,
        otp: Option<&str>,
    ) -> Result<serde_json::Value, Error> {
        let (url, registry_url) = self.packument_url(&RegistryPackage::configured(name));

        let mut req = self.authed_for_package(
            self.http_for_package(&registry_url, name)
                .put(&url)
                .header("Content-Type", "application/json")
                .json(body),
            &registry_url,
            name,
        );
        if let Some(code) = otp {
            req = req.header("npm-otp", code);
        }

        let resp = self.send_retried(req).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::RegistryWrite {
                status: status.as_u16(),
                body,
            });
        }
        let value: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        Ok(value)
    }

    /// Drop any on-disk *full* packument cache entry for `package`, if one
    /// exists. Call this after a successful mutating PUT (deprecate,
    /// dist-tag, ...) so subsequent `aube view` calls don't serve the
    /// pre-mutation document for the remaining TTL window. Missing files
    /// and I/O errors are swallowed — the cache is advisory, not load
    /// bearing.
    pub fn invalidate_full_packument_cache(&self, package: &RegistryPackage, cache_dir: &Path) {
        let registry_url = self.registry_url_for(package);
        if let Some(path) = packument_full_cache_path(cache_dir, package.name(), &registry_url) {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Fetch the authoritative dist-tag map for a package from the
    /// registry's `/-/package/<pkg>/dist-tags` endpoint. This is the
    /// same endpoint `npm dist-tag ls` calls. A GET against this
    /// endpoint doesn't require auth for public packages, but we still
    /// attach the user's token so private packages Just Work.
    pub async fn fetch_dist_tags(
        &self,
        name: &str,
    ) -> Result<std::collections::BTreeMap<String, String>, Error> {
        let registry_url = self.config_registry_for(name);
        let url = dist_tag_root_url(registry_url, name);
        let resp = self
            .send_metadata_with_retry(&format!("dist-tags {name}"), || {
                self.authed_get_for_package(&url, registry_url, name)
            })
            .await?;
        let resp = check_dist_tag_status(resp, name).await?;
        let map: std::collections::BTreeMap<String, String> =
            resp.error_for_status()?.json().await?;
        Ok(map)
    }

    /// Create or update a dist-tag for a package. The npm registry
    /// expects a PUT with a JSON-string body — e.g. `"1.2.3"`, *with*
    /// the quotes — and Content-Type: application/json. Requires auth.
    pub async fn put_dist_tag(
        &self,
        name: &str,
        tag: &str,
        version: &str,
        otp: Option<&str>,
    ) -> Result<(), Error> {
        let registry_url = self.config_registry_for(name);
        let url = dist_tag_url(registry_url, name, tag);

        // serde_json is already a workspace dep and used elsewhere in
        // this file; hand-serializing would miss control-character
        // escapes and other edge cases. The output is always a JSON
        // string literal like `"1.2.3"`.
        let body = serde_json::to_string(version).map_err(std::io::Error::other)?;

        let mut req = self
            .http_for_package(registry_url, name)
            .put(&url)
            .header("Content-Type", "application/json")
            .body(body);
        if self.config.is_public_npmjs(name) {
            req = req.header("npm-auth-type", "web");
        }
        let req = if let Some(code) = otp {
            req.header("npm-otp", code)
        } else {
            req
        };
        let request = self.authed_for_package(req, registry_url, name);
        let resp = self.send_retried(request).await?;
        let resp = check_dist_tag_status(resp, name).await?;
        resp.error_for_status()?;
        Ok(())
    }

    /// Remove a dist-tag from a package. Registry DELETE against
    /// `/-/package/<pkg>/dist-tags/<tag>`. Requires auth.
    pub async fn delete_dist_tag(
        &self,
        name: &str,
        tag: &str,
        otp: Option<&str>,
    ) -> Result<(), Error> {
        let registry_url = self.config_registry_for(name);
        let url = dist_tag_url(registry_url, name, tag);
        let mut req = self.http_for_package(registry_url, name).delete(&url);
        if self.config.is_public_npmjs(name) {
            req = req.header("npm-auth-type", "web");
        }
        let req = if let Some(code) = otp {
            req.header("npm-otp", code)
        } else {
            req
        };
        let request = self.authed_for_package(req, registry_url, name);
        let resp = self.send_retried(request).await?;
        // 404 here is ambiguous: package doesn't exist vs tag doesn't
        // exist on this package. Surface the `name@tag` form so the
        // caller can render it either way.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound(format!("{name}@{tag}")));
        }
        // 401 -> Unauthorized (run `aube login`); 403 -> Forbidden with
        // the registry's response body preserved (a 403 is an
        // authenticated-but-not-permitted rejection — `aube login` won't
        // fix it, and the actionable detail is in the body).
        if let Some(err) = map_dist_tag_error(&resp, name) {
            return Err(forbidden_with_body(err, resp).await);
        }
        resp.error_for_status()?;
        Ok(())
    }

    /// Where the registry of `package` has its archive, unless the packument says otherwise.
    pub fn tarball_url(&self, package: &RegistryPackage, version: &str) -> String {
        let registry = self.registry_url_for(package);
        aube_util::url::registry_tarball(&registry, package.name(), version)
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn package_search_uses_registry_endpoint_and_parses_descriptions() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/-/v1/search"))
            .and(query_param("text", "rea"))
            .and(query_param("size", "5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "objects": [{
                    "package": {
                        "name": "react",
                        "version": "19.1.0",
                        "description": "React is a JavaScript library"
                    }
                }]
            })))
            .mount(&server)
            .await;

        let client = RegistryClient::new(&server.uri());
        let results = client
            .search_packages("rea", 5, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(
            results,
            vec![PackageSearchResult {
                name: "react".to_string(),
                version: "19.1.0".to_string(),
                description: Some("React is a JavaScript library".to_string()),
            }]
        );
    }

    #[tokio::test]
    async fn scoped_package_search_uses_its_configured_registry() {
        let default_server = MockServer::start().await;
        let scoped_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/-/v1/search"))
            .and(query_param("text", "@acme/tool"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "objects": [{
                    "package": {"name": "@acme/tool", "version": "2.0.0"}
                }]
            })))
            .expect(1)
            .mount(&scoped_server)
            .await;

        let mut config = crate::config::NpmConfig {
            registry: default_server.uri(),
            ..Default::default()
        };
        config
            .scoped_registries
            .insert("@acme".to_string(), scoped_server.uri());
        let client = RegistryClient::from_config(config);
        let results = client
            .search_packages("@acme/tool", 5, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(results[0].name, "@acme/tool");
    }

    #[tokio::test]
    async fn incomplete_scope_search_uses_its_configured_registry() {
        let default_server = MockServer::start().await;
        let scoped_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/-/v1/search"))
            .and(query_param("text", "@acme"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "objects": [{
                    "package": {"name": "@acme/tool", "version": "2.0.0"}
                }]
            })))
            .expect(1)
            .mount(&scoped_server)
            .await;

        let mut config = crate::config::NpmConfig {
            registry: default_server.uri(),
            ..Default::default()
        };
        config
            .scoped_registries
            .insert("@acme".to_string(), scoped_server.uri());
        let client = RegistryClient::from_config(config);
        let results = client
            .search_packages("@acme", 5, std::time::Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(results[0].name, "@acme/tool");
    }
}
