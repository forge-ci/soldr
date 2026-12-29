use super::*;
use std::fs::{File, FileTimes};

fn candidate(root: &Path, key: &str, names: &[&str], bytes: &str) -> PathBuf {
    let store = root.join(format!("nightly-host-{key}"));
    let release = store.join("nightly-host/release");
    std::fs::create_dir_all(release.join(".fingerprint/dep")).unwrap();
    std::fs::write(release.join(".cargo-lock"), []).unwrap();
    std::fs::write(release.join(".fingerprint/dep/lib-dep"), bytes).unwrap();
    let paths: Vec<_> = names.iter().map(PathBuf::from).collect();
    record_libraries(&store, &paths).unwrap();
    std::fs::write(store.join(".last-used"), []).unwrap();
    std::fs::create_dir_all(store.join(".soldr-links")).unwrap();
    store
}

fn seeded_bytes(store: &Path) -> String {
    std::fs::read_to_string(store.join("nightly-host/release/.fingerprint/dep/lib-dep")).unwrap()
}

#[test]
fn seed_prefers_shared_libraries_then_recency_and_preserves_timestamps() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let best = candidate(tmp.path(), "best", &["one", "two"], "best");
    candidate(tmp.path(), "newer", &["one"], "newer");
    let new = tmp.path().join("nightly-host-new");
    seed_store(
        tmp.path(),
        &new,
        "nightly",
        "host",
        &["one".into(), "two".into()],
    )
    .unwrap();
    assert_eq!(seeded_bytes(&new), "best");
    let artifact = "nightly-host/release/.fingerprint/dep/lib-dep";
    assert_eq!(
        std::fs::metadata(best.join(artifact))
            .unwrap()
            .modified()
            .unwrap(),
        std::fs::metadata(new.join(artifact))
            .unwrap()
            .modified()
            .unwrap()
    );
    assert!(!new.join(".soldr-links").exists());
    assert!(!new.join(".last-used").exists());
    assert!(!new.join("nightly-host/release/.cargo-lock").exists());
    std::fs::write(new.join(artifact), "changed").unwrap();
    assert_eq!(
        seeded_bytes(&best),
        "best",
        "seeded files must have independent writable inodes"
    );
}

#[test]
fn seed_skips_busy_stores_and_other_toolchains_and_keeps_existing_destination() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let busy = candidate(tmp.path(), "busy", &["one", "two"], "busy");
    let lock = File::options()
        .read(true)
        .write(true)
        .open(busy.join("nightly-host/release/.cargo-lock"))
        .unwrap();
    let _guard = kernal_api::platform::fs::try_lock_exclusive(&lock).unwrap();
    candidate(tmp.path(), "ready", &["one"], "ready");
    let other = tmp.path().join("nightly-other-host-other");
    std::fs::create_dir_all(&other).unwrap();
    let new = tmp.path().join("nightly-host-new");
    seed_store(
        tmp.path(),
        &new,
        "nightly",
        "host",
        &["one".into(), "two".into()],
    )
    .unwrap();
    assert_eq!(seeded_bytes(&new), "ready");
    seed_store(tmp.path(), &new, "nightly", "host", &["two".into()]).unwrap();
    assert_eq!(seeded_bytes(&new), "ready");
    let absent = tmp.path().join("another-host-new");
    seed_store(tmp.path(), &absent, "another", "host", &[]).unwrap();
    assert!(!absent.exists());
}

#[test]
fn seed_uses_newest_store_when_overlap_ties_and_recognizes_legacy_libraries() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let old = candidate(tmp.path(), "old", &["one"], "old");
    File::options()
        .write(true)
        .open(old.join(".last-used"))
        .unwrap()
        .set_times(FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
    candidate(tmp.path(), "newest", &["one"], "newest");
    let new = tmp.path().join("nightly-host-new");
    seed_store(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
    assert_eq!(seeded_bytes(&new), "newest");
    let legacy = tmp.path().join("legacy/nightly-host/release");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("libone@nightly-host.so"), []).unwrap();
    assert!(candidate_names(&tmp.path().join("legacy"), "nightly-host").contains("one"));
}

#[test]
fn seeded_store_has_its_own_gc_lifetime() {
    use super::super::gc::{self, PruneDecision};

    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("stores");
    std::fs::create_dir_all(&root).unwrap();
    let source = candidate(&root, "source", &["one"], "source");
    let new = root.join("nightly-host-new");
    seed_store(&root, &new, "nightly", "host", &["one".into()]).unwrap();
    let target = tmp.path().join("target");
    super::super::link_libraries_dir(&target, &new).unwrap();
    gc::register_link(&target, &new).unwrap();
    assert!(source.join(".last-used").is_file());
    assert!(new.join(".last-used").is_file());
    assert_eq!(
        std::fs::read_dir(source.join(".soldr-links"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(new.join(".soldr-links")).unwrap().count(),
        1
    );

    let prune = || {
        let mut skipped = std::collections::BTreeMap::new();
        let removed = gc::prune_with_decisions(&root, 0, false, |key, decision| {
            skipped.insert(key.to_path_buf(), decision);
        })
        .unwrap()
        .expect("the isolated store-wide GC lock should be available");
        (removed, skipped)
    };
    // Older than the recent-use grace (soldr#4400), which would otherwise
    // keep the donor before the busy and link checks are reached.
    for store in [&source, &new] {
        kernal_api::fs::set_file_mtime(
            &store.join(".last-used"),
            kernal_api::fs::FileTime::from_unix_time(100, 0),
        )
        .unwrap();
    }
    let donor_lock = gc::lock_key(&source).unwrap();
    let (removed, skipped) = prune();
    assert!(removed.is_empty(), "{removed:?}, {skipped:?}");
    assert_eq!(
        skipped.get(&source),
        Some(&PruneDecision::Busy),
        "{skipped:?}"
    );
    assert_eq!(
        skipped.get(&new),
        Some(&PruneDecision::Linked),
        "{skipped:?}"
    );
    drop(donor_lock);

    let (removed, skipped) = prune();
    assert_eq!(removed, vec![source], "{skipped:?}");
    assert_eq!(
        skipped.get(&new),
        Some(&PruneDecision::Linked),
        "{skipped:?}"
    );
    assert_eq!(seeded_bytes(&new), "source");
    crate::platform::fs::links::remove(&target.join("dylint/libraries")).unwrap();
    let (removed, skipped) = prune();
    assert_eq!(removed, vec![new], "{skipped:?}");
}

#[test]
fn legacy_store_can_seed_a_new_target_aware_key() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = candidate(tmp.path(), "old", &["one"], "legacy");
    std::fs::rename(source, tmp.path().join("nightly-0123456789abcdef")).unwrap();
    let wrong = candidate(tmp.path(), "wrong", &["one"], "wrong triple");
    std::fs::rename(wrong.join("nightly-host"), wrong.join("nightly-other")).unwrap();
    std::fs::rename(wrong, tmp.path().join("nightly-fedcba9876543210")).unwrap();
    let new = tmp.path().join("nightly-host-new");
    seed_store(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
    assert_eq!(seeded_bytes(&new), "legacy");
}

#[test]
fn seeded_scripts_rerun_to_refresh_absolute_output_paths() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = candidate(tmp.path(), "source", &["one"], "source");
    let fingerprints = source.join("nightly-host/release/.fingerprint/dep");
    std::fs::write(
        fingerprints.join("run-build-script-build-script-build"),
        "old-root",
    )
    .unwrap();
    std::fs::write(
        fingerprints.join("run-build-script-build-script-build.json"),
        "old-root",
    )
    .unwrap();
    std::fs::write(
        fingerprints.join("build-script-build-script-build"),
        "compiled",
    )
    .unwrap();
    let new = tmp.path().join("nightly-host-new");
    seed_store(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
    let fingerprints = new.join("nightly-host/release/.fingerprint/dep");
    assert!(!fingerprints
        .join("run-build-script-build-script-build")
        .exists());
    assert!(!fingerprints
        .join("run-build-script-build-script-build.json")
        .exists());
    assert!(fingerprints
        .join("build-script-build-script-build")
        .is_file());
}

#[test]
fn seed_preserves_internal_output_links_and_rejects_external_links() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let source = candidate(tmp.path(), "source", &["one"], "source");
    let artifact = source.join("nightly-host/release/.fingerprint/dep/lib-dep");
    if crate::platform::fs::links::create(&artifact.to_string_lossy(), &source.join("alias"), false)
        .is_err()
    {
        return; // Unprivileged hosts may not create links.
    }
    let new = tmp.path().join("nightly-host-new");
    seed_store(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
    assert_eq!(
        std::fs::read_to_string(new.join("alias")).unwrap(),
        "source"
    );
    assert!(new
        .join("alias")
        .canonicalize()
        .unwrap()
        .starts_with(new.canonicalize().unwrap()));
    let outside = tmp.path().join("outside");
    std::fs::write(&outside, "outside").unwrap();
    crate::platform::fs::links::create(&outside.to_string_lossy(), &source.join("external"), false)
        .unwrap();
    let staging = tmp.path().join("staging");
    std::fs::create_dir_all(&staging).unwrap();
    assert!(copy_tree(&source, &staging, &source, &tmp.path().join("final")).is_err());
}

/// LINT-05 (soldr#5767): `seed_store` must seed modern `cargo-dylint 6.6`
/// per-crate and `<store>/shared` layouts (no legacy `<channel>-<triple>/`
/// dir) and scrub `build-dir-new-layout` build-script run fingerprints while
/// keeping compiled build-script executable fingerprints intact.
#[test]
fn lint_05_seed_supports_dylint_66_layout_and_scrubs_build_dir_new_layout_fingerprints() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let donor = tmp
        .path()
        .join("nightly-2026-11-13-x86_64-unknown-linux-gnu-1111111111111111");
    let release = donor.join("soldr_dylints/release");
    let new_fp = release.join("build/zmij/80a2041b1bdbf906/fingerprint");
    let legacy_fp = release.join(".fingerprint/dep-aaaa");
    std::fs::create_dir_all(&new_fp).unwrap();
    std::fs::create_dir_all(&legacy_fp).unwrap();
    std::fs::write(release.join(".cargo-lock"), []).unwrap();
    std::fs::write(new_fp.join("run-build-script-build-script-build"), "stale").unwrap();
    std::fs::write(
        new_fp.join("run-build-script-build-script-build.json"),
        "stale",
    )
    .unwrap();
    std::fs::write(new_fp.join("build-script-build-script-build"), "compiled").unwrap();
    std::fs::write(new_fp.join("lib-zmij"), "warm-lib").unwrap();
    std::fs::write(
        legacy_fp.join("run-build-script-build-script-build"),
        "stale",
    )
    .unwrap();
    std::fs::write(legacy_fp.join("lib-dep"), "warm-legacy").unwrap();
    record_libraries(&donor, &[PathBuf::from("dylints/soldr_dylints")]).unwrap();
    std::fs::write(donor.join(".last-used"), []).unwrap();

    let new = tmp
        .path()
        .join("nightly-2026-11-13-x86_64-unknown-linux-gnu-2222222222222222");
    // Pass a host-qualified channel to also verify LINT-03 canonicalization in seed_store.
    seed_store(
        tmp.path(),
        &new,
        "nightly-2026-11-13-x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        &[PathBuf::from("dylints/soldr_dylints")],
    )
    .unwrap();

    assert!(
        new.is_dir(),
        "seed_store must seed from a cargo-dylint 6.6 donor without <channel>-<triple>/"
    );
    let seeded_new_fp = new.join("soldr_dylints/release/build/zmij/80a2041b1bdbf906/fingerprint");
    let seeded_legacy_fp = new.join("soldr_dylints/release/.fingerprint/dep-aaaa");
    assert!(!seeded_new_fp
        .join("run-build-script-build-script-build")
        .exists());
    assert!(!seeded_new_fp
        .join("run-build-script-build-script-build.json")
        .exists());
    assert!(seeded_new_fp
        .join("build-script-build-script-build")
        .is_file());
    assert!(seeded_new_fp.join("lib-zmij").is_file());
    assert!(!seeded_legacy_fp
        .join("run-build-script-build-script-build")
        .exists());
    assert!(seeded_legacy_fp.join("lib-dep").is_file());

    // A Dylint 6.6 donor holding a lock on `<store>/shared/release/.cargo-lock`
    // must be skipped cleanly instead of snapshotting a live writer.
    let busy_donor = tmp
        .path()
        .join("nightly-2026-11-13-x86_64-unknown-linux-gnu-3333333333333333");
    let shared_release = busy_donor.join("shared/release");
    std::fs::create_dir_all(&shared_release).unwrap();
    std::fs::write(shared_release.join(".cargo-lock"), []).unwrap();
    record_libraries(
        &busy_donor,
        &[
            PathBuf::from("dylints/soldr_dylints"),
            PathBuf::from("dylints/extra_lint"),
        ],
    )
    .unwrap();
    std::fs::write(busy_donor.join(".last-used"), []).unwrap();
    let busy_lock = File::options()
        .read(true)
        .write(true)
        .open(shared_release.join(".cargo-lock"))
        .unwrap();
    let _busy_guard = kernal_api::platform::fs::try_lock_exclusive(&busy_lock).unwrap();

    let new_2 = tmp
        .path()
        .join("nightly-2026-11-13-x86_64-unknown-linux-gnu-4444444444444444");
    seed_store(
        tmp.path(),
        &new_2,
        "nightly-2026-11-13",
        "x86_64-unknown-linux-gnu",
        &[
            PathBuf::from("dylints/soldr_dylints"),
            PathBuf::from("dylints/extra_lint"),
        ],
    )
    .unwrap();
    assert!(new_2.join("soldr_dylints/release").is_dir());
    assert!(!new_2.join("shared").exists());
}
