use super::cache::{cached_is_fresh, packument_cache_path, read_cached_packument};
use super::*;
use crate::{Packument, RegistryPackage};

fn packument() -> Packument {
    Packument {
        name: "demo".to_owned(),
        modified: None,
        versions: BTreeMap::new(),
        dist_tags: BTreeMap::new(),
        time: BTreeMap::new(),
    }
}

#[test]
fn stale_primer_seed_revalidates() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    let packument = packument();

    client.seed_packument_cache(
        &RegistryPackage::configured("demo"),
        dir.path(),
        &packument,
        Some("etag"),
        Some("last-modified"),
        false,
    );

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert_eq!(cached.fetched_at, 0);
    assert_eq!(cached.max_age_secs, Some(0));
    assert!(!cached_is_fresh(cached.fetched_at, cached.max_age_secs));
}

#[test]
fn fresh_primer_seed_skips_revalidation() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    let packument = packument();

    client.seed_packument_cache(
        &RegistryPackage::configured("demo"),
        dir.path(),
        &packument,
        Some("etag"),
        Some("last-modified"),
        true,
    );

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert!(cached.fetched_at > 0);
    assert_eq!(cached.max_age_secs, None);
    assert!(cached_is_fresh(cached.fetched_at, cached.max_age_secs));
}

#[test]
fn stale_seed_is_reported_for_revalidation() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    let packument = packument();

    client.seed_packument_cache(
        &RegistryPackage::configured("demo"),
        dir.path(),
        &packument,
        None,
        None,
        false,
    );

    let lookup = client.cached_packument_lookup(&RegistryPackage::configured("demo"), dir.path());
    assert!(lookup.stale);
    assert!(lookup.packument.is_none());
}

#[test]
fn replace_packument_cache_overwrites_stale_seed() {
    let dir = tempfile::tempdir().unwrap();
    let client = RegistryClient::new("https://registry.npmjs.org/");
    let primer = packument();
    let mut live = packument();
    live.name = "demo-live".to_owned();

    client.seed_packument_cache(
        &RegistryPackage::configured("demo"),
        dir.path(),
        &primer,
        Some("etag"),
        None,
        false,
    );
    client.replace_packument_cache(&RegistryPackage::configured("demo"), dir.path(), &live);

    let path = packument_cache_path(dir.path(), "demo", "https://registry.npmjs.org/").unwrap();
    let cached = read_cached_packument(&path).unwrap();
    assert_eq!(cached.packument.name, "demo-live");
    assert!(cached.fetched_at > 0);
    assert_eq!(cached.max_age_secs, None);
    assert!(cached_is_fresh(cached.fetched_at, cached.max_age_secs));
}

/// An abbreviated-tier entry stores the typed parse, so one an older parse
/// wrote lacks what the current parse keeps. Only `--offline` reads it, and
/// it is refetched without validators: a 304 would keep the old parse.
#[test]
fn an_entry_from_an_older_parse_is_refetched_online_and_served_offline() {
    let registry = "https://registry.npmjs.org/";
    let dir = tempfile::tempdir().unwrap();
    let path = packument_cache_path(dir.path(), "demo", registry).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let written_before_the_format_field = serde_json::json!({
        "etag": "\"abc\"",
        "last_modified": "Thu, 01 Jan 2026 00:00:00 GMT",
        "fetched_at": super::cache::now_secs(),
        "packument": packument(),
    });
    std::fs::write(&path, written_before_the_format_field.to_string()).unwrap();
    let current = tempfile::tempdir().unwrap();
    let demo = RegistryPackage::configured("demo");
    RegistryClient::new(registry).replace_packument_cache(&demo, current.path(), &packument());

    let cached = read_cached_packument(&path).unwrap();
    assert_eq!(
        (cached.etag, cached.last_modified),
        (None, None),
        "a conditional refetch would keep the old parse on a 304"
    );
    let served = |dir: &std::path::Path, mode: NetworkMode| {
        let lookup = RegistryClient::new(registry)
            .with_network_mode(mode)
            .cached_packument_lookup(&demo, dir);
        (lookup.packument.is_some(), lookup.outdated)
    };
    let modes = [
        NetworkMode::Online,
        NetworkMode::PreferOffline,
        NetworkMode::Offline,
    ];
    assert_eq!(
        modes.map(|mode| served(dir.path(), mode)),
        [(false, false), (false, false), (true, true)],
        "(served, outdated) for an entry an older parse wrote, per mode"
    );
    assert_eq!(
        modes.map(|mode| served(current.path(), mode)),
        [(true, false); 3],
        "(served, outdated) for a fresh current entry, per mode"
    );
}

#[test]
fn default_registry_detection_ignores_trailing_slash() {
    assert!(
        RegistryClient::new("https://registry.npmjs.org")
            .uses_default_npm_registry_for(&RegistryPackage::configured("demo"))
    );
    assert!(
        RegistryClient::new("https://registry.npmjs.org/")
            .uses_default_npm_registry_for(&RegistryPackage::configured("demo"))
    );
}
