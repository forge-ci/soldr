use super::*;
use std::fs::{File, FileTimes};

fn seed_for_test(
    root: &Path,
    store: &Path,
    channel: &str,
    triple: &str,
    libraries: &[PathBuf],
) -> std::io::Result<()> {
    let lock = gc::lock_key(store)?;
    seed_store(root, store, channel, triple, libraries, &lock)
}

fn candidate(root: &Path, key: &str, names: &[&str], bytes: &str) -> PathBuf {
    let store = root.join(format!("nightly-host-{key}"));
    let release = store.join("nightly-host/release");
    std::fs::create_dir_all(release.join(".fingerprint/dep")).unwrap();
    std::fs::write(release.join(".cargo-lock"), []).unwrap();
    std::fs::write(release.join(".fingerprint/dep/lib-dep"), bytes).unwrap();
    let paths: Vec<_> = names.iter().map(PathBuf::from).collect();
    let lock = gc::lock_key(&store).unwrap();
    record_libraries(&store, &paths, &lock).unwrap();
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
    seed_for_test(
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
    seed_for_test(
        tmp.path(),
        &new,
        "nightly",
        "host",
        &["one".into(), "two".into()],
    )
    .unwrap();
    assert_eq!(seeded_bytes(&new), "ready");
    seed_for_test(tmp.path(), &new, "nightly", "host", &["two".into()]).unwrap();
    assert_eq!(seeded_bytes(&new), "ready");
    let absent = tmp.path().join("another-host-new");
    seed_for_test(tmp.path(), &absent, "another", "host", &[]).unwrap();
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
    seed_for_test(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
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
    seed_for_test(&root, &new, "nightly", "host", &["one".into()]).unwrap();
    let target = tmp.path().join("target");
    super::super::link_libraries_dir(&target, &new).unwrap();
    let new_lock = gc::lock_key(&new).unwrap();
    gc::register_link(&target, &new, &new_lock).unwrap();
    drop(new_lock);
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
    seed_for_test(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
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
    seed_for_test(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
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
    seed_for_test(tmp.path(), &new, "nightly", "host", &["one".into()]).unwrap();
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
    let final_dir = tmp.path().join("final");
    let allowed = BTreeSet::new();
    let ctx = SeedTreeContext {
        donor_root: DonorStoreRoot::new(&source),
        staging_root: StagingStoreRoot::new(&staging),
        final_root: FinalStoreRoot::new(&final_dir),
        allowed_libraries: &allowed,
        reflink: VolumeReflinkState::new(),
    };
    let lease = DonorSnapshotLease::try_acquire(&source).unwrap();
    assert!(copy_tree_with_context(&ctx, &lease).is_err());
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
    let donor_lock = gc::lock_key(&donor).unwrap();
    record_libraries(
        &donor,
        &[PathBuf::from("dylints/soldr_dylints")],
        &donor_lock,
    )
    .unwrap();
    drop(donor_lock);
    std::fs::write(donor.join(".last-used"), []).unwrap();

    let new = tmp
        .path()
        .join("nightly-2026-11-13-x86_64-unknown-linux-gnu-2222222222222222");
    // Pass a host-qualified channel to also verify LINT-03 canonicalization in seed_store.
    seed_for_test(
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
    let busy_donor_lock = gc::lock_key(&busy_donor).unwrap();
    record_libraries(
        &busy_donor,
        &[
            PathBuf::from("dylints/soldr_dylints"),
            PathBuf::from("dylints/extra_lint"),
        ],
        &busy_donor_lock,
    )
    .unwrap();
    drop(busy_donor_lock);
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
    seed_for_test(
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

/// ADV5-03 + ST-03 RED -> GREEN: on ext4 (`EOPNOTSUPP` / `ErrorKind::Unsupported`),
/// `VolumeReflinkState` latches copy-only after the FIRST attempt (1 attempt
/// across 20 files, zero thrash), unlinks any partial destination left by a
/// failed reflink before falling back to copy, and makes read-only donor files
/// writable in the seeded store. Meanwhile `InvalidInput` (`EINVAL` / btrfs
/// `FS_NOCOW_FL`) and transient errors do NOT latch the volume off.
#[test]
fn adv5_03_ext4_reflink_latch_stops_after_first_unsupported_and_makes_files_writable() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let donor = tmp.path().join("donor");
    let staging = tmp.path().join("staging");
    let final_dir = tmp.path().join("final");
    let deps_dir = donor.join("shared/release/deps");
    std::fs::create_dir_all(&deps_dir).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    for i in 0..20 {
        let f = deps_dir.join(format!("dep_{i:02}.rlib"));
        std::fs::write(&f, format!("payload-{i}")).unwrap();
        let mut perms = std::fs::metadata(&f).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&f, perms).unwrap();
    }

    let allowed = BTreeSet::new();
    let ctx = SeedTreeContext {
        donor_root: DonorStoreRoot::new(&donor),
        staging_root: StagingStoreRoot::new(&staging),
        final_root: FinalStoreRoot::new(&final_dir),
        allowed_libraries: &allowed,
        reflink: VolumeReflinkState::new(),
    };
    copy_tree_inner(&donor, &staging, &ctx, &|_src, dst| {
        // Leave a partial empty file behind before returning Unsupported (ext4 EOPNOTSUPP).
        std::fs::write(dst, b"partial-junk")?;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "simulated ext4 EOPNOTSUPP",
        ))
    })
    .unwrap();

    assert_eq!(
        ctx.reflink.reflink_attempts(),
        1,
        "ADV5-03: ext4 UnsupportedOnVolume must latch after 1 attempt across 20 files"
    );
    assert!(ctx.reflink.is_volume_unsupported());
    for i in 0..20 {
        let seeded = staging.join(format!("shared/release/deps/dep_{i:02}.rlib"));
        assert_eq!(
            std::fs::read_to_string(&seeded).unwrap(),
            format!("payload-{i}")
        );
        assert!(
            !std::fs::metadata(&seeded).unwrap().permissions().readonly(),
            "ADV5-03: seeded file must be writable even when donor was read-only"
        );
    }

    // Verify IneligibleFile (EINVAL / FS_NOCOW_FL) and Transient do NOT latch volume off.
    let state = VolumeReflinkState::new();
    state.record_error(classify_reflink_error(&std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "btrfs nocow",
    )));
    assert!(
        state.should_try_reflink(),
        "ST-02/ST-03: single IneligibleFile must NOT disable reflink for volume"
    );
    state.record_error(classify_reflink_error(&std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "transient EINTR",
    )));
    assert!(
        state.should_try_reflink(),
        "ST-02/ST-03: transient error must NOT disable reflink for volume"
    );
    state.record_error(classify_reflink_error(&std::io::Error::new(
        std::io::ErrorKind::CrossesDevices,
        "EXDEV",
    )));
    assert!(
        !state.should_try_reflink(),
        "ST-03: CrossesDevices must latch volume reflink off"
    );
}

/// ADV5-02 RED -> GREEN: `seed_store` skips donor `.soldr-source-digest-*`
/// markers, skips foreign compiled `.so`s not in the destination library set,
/// skips dangling symlinks instead of aborting, and skips donors locked by
/// `gc::lock_key` or holding `debug/.cargo-build-lock`.
#[test]
fn adv5_02_seed_strips_freshness_stamps_foreign_so_dangling_links_and_respects_locks() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let donor = candidate(tmp.path(), "donor", &["keep_lint", "foreign_lint"], "warm");
    let release = donor.join("nightly-host/release");
    std::fs::write(
        donor.join("nightly-host/.soldr-source-digest-keep_lint"),
        "stale-donor-digest",
    )
    .unwrap();
    std::fs::write(release.join("libforeign_lint@nightly-host.so"), b"foreign").unwrap();
    std::fs::write(release.join("libkeep_lint@nightly-host.so"), b"keep").unwrap();
    let _ = crate::platform::fs::links::create(
        "missing_target_dir",
        &donor.join("dangling_variant"),
        true,
    );

    // Hold exclusive key lock on donor (simulating concurrent gc::prune or
    // reconcile_store_libraries) -> seed must skip donor instead of racing!
    let held_key = gc::lock_key(&donor).unwrap();
    let skipped_dest = tmp.path().join("nightly-host-skipped");
    seed_for_test(
        tmp.path(),
        &skipped_dest,
        "nightly",
        "host",
        &["keep_lint".into()],
    )
    .unwrap();
    assert!(
        !skipped_dest.exists(),
        "ADV5-02: seed_store must skip donor held under ExclusiveKeyLock"
    );
    drop(held_key);

    // Hold `debug/.cargo-build-lock` on donor -> seed must skip donor!
    let debug_dir = donor.join("nightly-host/debug");
    std::fs::create_dir_all(&debug_dir).unwrap();
    let build_lock_path = debug_dir.join(".cargo-build-lock");
    std::fs::write(&build_lock_path, []).unwrap();
    let build_lock_file = File::options()
        .read(true)
        .write(true)
        .open(&build_lock_path)
        .unwrap();
    let held_build_lock = kernal_api::platform::fs::try_lock_exclusive(&build_lock_file).unwrap();
    let skipped_debug = tmp.path().join("nightly-host-skipped-debug");
    seed_for_test(
        tmp.path(),
        &skipped_debug,
        "nightly",
        "host",
        &["keep_lint".into()],
    )
    .unwrap();
    assert!(
        !skipped_debug.exists(),
        "ADV5-02: seed_store must skip donor holding debug/.cargo-build-lock"
    );
    drop(held_build_lock);
    drop(build_lock_file);

    // Once donor is idle, seed succeeds, strips freshness stamps & foreign .so,
    // and tolerates the dangling symlink without aborting.
    let dest = tmp.path().join("nightly-host-seeded");
    seed_for_test(tmp.path(), &dest, "nightly", "host", &["keep_lint".into()]).unwrap();
    assert!(dest.is_dir());
    assert!(
        !dest
            .join("nightly-host/.soldr-source-digest-keep_lint")
            .exists(),
        "ADV5-02: donor .soldr-source-digest-* must never leak into seeded store"
    );
    assert!(
        !dest
            .join("nightly-host/release/libforeign_lint@nightly-host.so")
            .exists(),
        "ADV5-02: foreign donor .so must not leak into seeded store"
    );
    assert!(dest
        .join("nightly-host/release/libkeep_lint@nightly-host.so")
        .is_file());
    assert!(!dest.join("nightly-host/debug/.cargo-build-lock").exists());
}
