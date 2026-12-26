use super::cache::*;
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

/// Older versions saved the metadata that came with the binary like this.
#[test]
fn an_entry_that_was_never_fetched_is_no_entry() {
    let dir = tempfile::tempdir().unwrap();
    let client =
        RegistryClient::new("https://registry.npmjs.org/").with_network_mode(NetworkMode::Offline);
    let registry = "https://registry.npmjs.org/";
    let abbreviated = packument_cache_path(dir.path(), "abbreviated", registry).unwrap();
    let full = packument_full_cache_path(dir.path(), "full", registry).unwrap();
    let save = |fetched_at| {
        let cached = CachedPackument {
            format: PACKUMENT_CACHE_FORMAT,
            etag: None,
            last_modified: None,
            fetched_at,
            max_age_secs: Some(0),
            packument: packument(),
        };
        write_cached_packument(&abbreviated, &cached).unwrap();
        let packument = serde_json::json!(packument());
        write_cached_full_packument(&full, None, None, fetched_at, Some(0), &packument).unwrap();
    };
    let found = || {
        [
            client
                .cached_packument_lookup(&RegistryPackage::configured("abbreviated"), dir.path())
                .packument
                .is_some(),
            client
                .cached_full_packument_lookup(&RegistryPackage::configured("full"), dir.path())
                .packument
                .is_some(),
            read_cached_full_packument(&full).is_some(),
        ]
    };

    save(1);
    assert_eq!(found(), [true; 3]);
    save(0);
    assert_eq!(found(), [false; 3]);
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
