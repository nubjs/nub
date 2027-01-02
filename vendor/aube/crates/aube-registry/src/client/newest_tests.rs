//! [`RegistryClient::ask_for_newest`], for the abbreviated and the full documents.
use super::*;
use crate::{Error, RegistryPackage, config::FetchPolicy};
use std::path::Path;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The newest version in the document that `client` gets, from the cache or the registry.
async fn newest(client: &RegistryClient, dir: &Path, full: bool) -> Result<String, Error> {
    let demo = RegistryPackage::configured("demo");
    if full {
        let packument = client.fetch_packument_with_time_cached(&demo, dir).await?;
        return Ok(packument.dist_tags["latest"].clone());
    }
    let packument = client.fetch_packument_cached(&demo, dir).await?;
    Ok(packument.dist_tags["latest"].clone())
}

/// Have `server` answer with `response` from now on, and forget what it was asked.
async fn answer(server: &MockServer, response: ResponseTemplate) {
    server.reset().await;
    let get = Mock::given(method("GET"));
    get.respond_with(response).mount(server).await;
}

fn document(newest: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("etag", "\"1\"")
        .set_body_json(serde_json::json!({
            "name": "demo",
            "dist-tags": { "latest": newest },
            "versions": {},
        }))
}

fn client(server: &MockServer) -> RegistryClient {
    let config = NpmConfig {
        registry: format!("{}/", server.uri()),
        ..Default::default()
    };
    let policy = FetchPolicy {
        retries: 0,
        ..FetchPolicy::default()
    };
    RegistryClient::from_config_with_policy(config, policy)
}

#[tokio::test]
async fn a_fresh_document_passes_unless_the_newest_version_is_wanted() {
    let demo = RegistryPackage::configured("demo");
    for full in [false, true] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        answer(&server, document("1.0.0")).await;
        newest(&client(&server), dir.path(), full).await.unwrap();

        answer(&server, document("1.0.1")).await;
        let cached = newest(&client(&server), dir.path(), full).await;
        assert_eq!(cached.unwrap(), "1.0.0", "full: {full}");
        let prefers_offline = client(&server).with_network_mode(NetworkMode::PreferOffline);
        prefers_offline.ask_for_newest(&demo);
        let cached = newest(&prefers_offline, dir.path(), full).await;
        assert_eq!(cached.unwrap(), "1.0.0", "full: {full}");

        // One that didn't change isn't sent again.
        server.reset().await;
        Mock::given(header("if-none-match", "\"1\""))
            .respond_with(ResponseTemplate::new(304))
            .expect(1)
            .mount(&server)
            .await;
        let asks = client(&server);
        asks.ask_for_newest(&demo);
        let unchanged = newest(&asks, dir.path(), full).await;
        assert_eq!(unchanged.unwrap(), "1.0.0", "full: {full}");

        answer(&server, document("1.0.1")).await;
        let asks = client(&server);
        asks.ask_for_newest(&demo);
        let fetched = newest(&asks, dir.path(), full).await;
        assert_eq!(fetched.unwrap(), "1.0.1", "full: {full}");
    }
}

#[tokio::test]
async fn a_fresh_document_passes_where_the_registry_gives_no_answer() {
    let demo = RegistryPackage::configured("demo");
    for full in [false, true] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        answer(&server, document("1.0.0")).await;
        newest(&client(&server), dir.path(), full).await.unwrap();

        answer(&server, ResponseTemplate::new(503)).await;
        let asks = client(&server);
        asks.ask_for_newest(&demo);
        // Two dependencies can want the same package.
        for _ in 0..2 {
            let cached = newest(&asks, dir.path(), full).await;
            assert_eq!(cached.unwrap(), "1.0.0", "full: {full}");
        }
        // It has no answer either, so the last word is the registry's.
        assert!(asks.distrust_cached(&demo));
        newest(&asks, dir.path(), full).await.unwrap_err();
        assert!(!asks.distrust_cached(&demo));

        answer(&server, ResponseTemplate::new(404)).await;
        let asks = client(&server);
        asks.ask_for_newest(&demo);
        let error = newest(&asks, dir.path(), full).await.unwrap_err();
        assert!(error.is_not_found(), "{error}");
    }
}
