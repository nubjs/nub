use super::cache::*;
use super::*;
use crate::Packument;

fn packument() -> Packument {
    Packument {
        name: "demo".to_owned(),
        modified: None,
        versions: BTreeMap::new(),
        dist_tags: BTreeMap::new(),
        time: BTreeMap::new(),
    }
}

/// Up to 0.11.7 the metadata bundled with the binary was saved like this.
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
                .cached_packument_lookup("abbreviated", dir.path())
                .packument
                .is_some(),
            client
                .cached_full_packument_lookup("full", dir.path())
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

#[test]
fn default_registry_detection_ignores_trailing_slash() {
    assert!(
        RegistryClient::new("https://registry.npmjs.org").uses_default_npm_registry_for("demo")
    );
    assert!(
        RegistryClient::new("https://registry.npmjs.org/").uses_default_npm_registry_for("demo")
    );
}
