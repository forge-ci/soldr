use std::time::{Duration, SystemTime};

use super::*;

fn put(store: &Path, body: &[u8], age_secs: u64) -> String {
    let digest = sha256_hex(body);
    let path = blob_path(store, &digest);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
        .unwrap();
    digest
}

fn store() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join("tmp")).unwrap();
    dir
}

#[test]
fn gc_evicts_least_recently_used_first() {
    let dir = store();
    let old = put(dir.path(), b"aaaa", 300);
    let mid = put(dir.path(), b"bbbb", 200);
    let recent = put(dir.path(), b"cccc", 100);
    // A hit on the oldest makes it the most recently used.
    touch(&blob_path(dir.path(), &old));
    let report = gc(dir.path(), 8).unwrap();
    assert_eq!(report.evicted, vec![mid.clone()], "LRU entry evicted");
    assert!(blob_path(dir.path(), &old).is_file(), "MRU entry kept");
    assert!(blob_path(dir.path(), &recent).is_file());
    assert_eq!(report.kept_bytes, 8);
    assert_eq!(stats(dir.path()).blobs, 2);
}

#[test]
fn verify_drops_corrupt_blobs_only() {
    let dir = store();
    let good = put(dir.path(), b"good bytes", 0);
    let bad = put(dir.path(), b"original", 0);
    fs::write(blob_path(dir.path(), &bad), b"bit rot!").unwrap();
    let report = verify(dir.path()).unwrap();
    assert_eq!(report.checked, 2);
    assert_eq!(report.removed, vec![bad.clone()]);
    assert!(
        !blob_path(dir.path(), &bad).exists(),
        "corrupt blob dropped"
    );
    assert!(blob_path(dir.path(), &good).is_file());
}

#[test]
fn index_needs_the_blob() {
    let dir = store();
    let digest = put(dir.path(), b"indexed", 0);
    index_record(dir.path(), "https://h/x", &digest).unwrap();
    assert_eq!(
        index_lookup(dir.path(), "https://h/x"),
        Some(digest.clone())
    );
    assert_eq!(index_lookup(dir.path(), "https://h/y"), None);
    fs::remove_file(blob_path(dir.path(), &digest)).unwrap();
    assert_eq!(index_lookup(dir.path(), "https://h/x"), None);
}

#[test]
fn proxy_gc_cleans_url_records_and_preserves_expectations() {
    let dir = store();
    let digest = put(dir.path(), b"cached", 100);
    index_record(dir.path(), "https://h/x", &digest).unwrap();
    expect_record(dir.path(), "h/x", &format!("sha256 {digest}")).unwrap();
    gc(dir.path(), 0).unwrap();
    assert_eq!(stats(dir.path()).index_entries, 0);
    assert!(expect_lookup(dir.path(), "h/x").is_some());
}

#[test]
fn proxy_loads_versioned_fleet_policy() {
    let dir = store();
    let policy = dir.path().join("fleet.yaml");
    let yaml = "url_cache:\n  version: 1\n  tiers:\n    downloads: {max_bytes: 42}\n  routes:\n    release: {prefix: github.com/, mode: immutable, tier: downloads}\n";
    fs::write(&policy, yaml).unwrap();
    assert!(super::super::routes::Routes::load(Some(&policy), dir.path()).is_ok());
    for (invalid, expected) in [
        (
            yaml.replace("tier: downloads", "tier: missing"),
            "unknown tier",
        ),
        (
            yaml.replace("max_bytes: 42", "max_bytes: 0"),
            "positive max_bytes",
        ),
        (
            yaml.replace("tier: downloads", "tier: downloads, ttl_secs: -1"),
            "expected u64",
        ),
        (
            yaml.replace("tier: downloads", "tier: downloads, typo: 1"),
            "unknown field",
        ),
    ] {
        fs::write(&policy, invalid).unwrap();
        let error = super::super::routes::Routes::load(Some(&policy), dir.path()).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
    fs::write(&policy, yaml.replace("version: 1", "version: 2")).unwrap();
    let error = super::super::routes::Routes::load(Some(&policy), dir.path()).unwrap_err();
    assert!(
        error.contains("unsupported proxy policy version"),
        "{error}"
    );
}
