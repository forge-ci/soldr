//! Tests for prune_target.rs. Included by prune_target.rs via
//! `#[path = "prune_target_tests.rs"] mod tests;` so the prune_target
//! file stays within the project LOC budget.

use super::*;
use kernal_api::fs::TemporaryDirectory;
use std::fs::File;

/// Convert a unix timestamp to a [`std::time::SystemTime`].
fn system_time_from_unix(seconds: u64) -> std::time::SystemTime {
    UNIX_EPOCH + std::time::Duration::from_secs(seconds)
}

fn touch(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    File::create(path).unwrap();
}

fn hold_cargo_lock(path: &Path) -> kernal_api::platform::fs::OwnedFileLock {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    kernal_api::platform::fs::try_lock_exclusive_owned(file).unwrap()
}

fn touch_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
}

/// Set the mtime on a file. This is intentionally file-only because
/// `set_modified` on a directory handle requires privileged access
/// on Windows.
fn set_mtime(path: &Path, unix_seconds: u64) {
    let when = system_time_from_unix(unix_seconds);
    let f = File::options()
        .write(true)
        .open(path)
        .expect("set_mtime: open writable handle");
    f.set_modified(when).expect("set_mtime: set_modified");
}

#[test]
fn split_hash_suffix_recognizes_directory_names() {
    let parsed = split_hash_suffix("foo-abc1234567890");
    assert_eq!(parsed, Some(("foo", "abc1234567890")));
}

#[test]
fn split_hash_suffix_recognizes_compound_names() {
    let parsed = split_hash_suffix("zccache_daemon-3ohgys91001go");
    assert_eq!(parsed, Some(("zccache_daemon", "3ohgys91001go")));
}

#[test]
fn split_hash_suffix_strips_known_extensions() {
    let parsed = split_hash_suffix("libfoo-abcdef1234567.rlib");
    assert_eq!(parsed, Some(("libfoo", "abcdef1234567")));
}

#[test]
fn split_hash_suffix_rejects_short_hashes() {
    assert!(split_hash_suffix("foo-abc123").is_none());
}

#[test]
fn split_hash_suffix_rejects_non_alphanumeric() {
    assert!(split_hash_suffix("foo-bar.baz_quux12345").is_none());
}

#[test]
fn split_hash_suffix_rejects_no_dash() {
    assert!(split_hash_suffix("no_hash_here_at_all").is_none());
}

#[test]
fn single_entry_prefix_is_kept() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let single = target
        .join("debug")
        .join(".fingerprint")
        .join("foo-abc1234567890");
    touch_dir(&single);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();

    assert_eq!(report.scanned, 1);
    assert_eq!(report.kept, 1);
    assert_eq!(report.deleted, 0);
    assert!(single.exists());
}

#[test]
fn multi_entry_prefix_keeps_newest() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug").join("deps");
    // Use file entries (.rlib) so mtime can be pinned deterministically
    // on Windows, where set_modified on a directory requires
    // privileged access.
    let oldest = parent.join("libfoo-aaaaaaaaaaaaa.rlib");
    let middle = parent.join("libfoo-bbbbbbbbbbbbb.rlib");
    let newest = parent.join("libfoo-ccccccccccccc.rlib");
    for f in [&oldest, &middle, &newest] {
        touch(f);
    }
    set_mtime(&oldest, 1_700_000_000);
    set_mtime(&middle, 1_700_000_100);
    set_mtime(&newest, 1_700_000_200);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();

    assert_eq!(report.scanned, 3);
    assert_eq!(report.kept, 1);
    assert_eq!(report.deleted, 2);
    assert!(newest.exists(), "newest file must survive");
    assert!(!oldest.exists(), "oldest must be deleted");
    assert!(!middle.exists(), "middle must be deleted");
}

#[test]
fn non_matching_names_untouched() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    // No hash suffix: should never be scanned.
    let script = target.join("debug").join("build-script.txt");
    touch(&script);
    // Looks like a name with hash but lives at top level (not under
    // a known subdir): should be ignored.
    let stray = target.join("debug").join("loose-aaaaaaaaaaaaa");
    touch_dir(&stray);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();
    assert_eq!(report.scanned, 0, "no entries should match the scan dirs");
    assert!(script.exists());
    assert!(stray.exists());
}

#[test]
fn buckets_are_per_subdirectory() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let fingerprint = target
        .join("debug")
        .join(".fingerprint")
        .join("foo-aaaaaaaaaaaaa");
    let deps = target
        .join("debug")
        .join("deps")
        .join("foo-bbbbbbbbbbbbb.rlib");
    let incremental = target
        .join("debug")
        .join("incremental")
        .join("foo-ccccccccccccc");
    touch_dir(&fingerprint);
    touch(&deps);
    touch_dir(&incremental);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();
    assert_eq!(report.scanned, 3);
    assert_eq!(report.kept, 3);
    assert_eq!(report.deleted, 0);
    assert!(fingerprint.exists());
    assert!(deps.exists());
    assert!(incremental.exists());
}

#[test]
fn dry_run_does_not_delete() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug").join("deps");
    let older = parent.join("libfoo-aaaaaaaaaaaaa.rlib");
    let newer = parent.join("libfoo-bbbbbbbbbbbbb.rlib");
    touch(&older);
    touch(&newer);
    set_mtime(&older, 1_700_000_000);
    set_mtime(&newer, 1_700_000_500);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: true,
        keep_latest: false,
    })
    .unwrap();
    assert_eq!(report.scanned, 2);
    assert_eq!(report.kept, 1);
    assert_eq!(report.deleted, 1);
    // Files must remain on disk because we asked for dry-run.
    assert!(older.exists(), "dry-run must not delete older entry");
    assert!(newer.exists(), "dry-run must not delete newer entry");
}

#[test]
fn refuses_when_cargo_lock_is_held() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug").join(".fingerprint");
    let entry = parent.join("foo-aaaaaaaaaaaaa");
    touch_dir(&entry);
    let _cargo_lock = hold_cargo_lock(&target.join(".cargo-lock"));

    let err = prune_target(&PruneTargetOptions {
        target_dir: target.clone(),
        dry_run: false,
        keep_latest: false,
    })
    .expect_err("must refuse when top-level lock exists");
    assert!(format!("{err}").contains(".cargo-lock"));
    assert!(entry.exists(), "no entries may be touched when refusing");
    assert!(target.join(".cargo-lock").exists(), "lock must survive");
}

#[test]
fn refuses_when_profile_cargo_lock_is_held() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug").join(".fingerprint");
    let entry = parent.join("foo-aaaaaaaaaaaaa");
    touch_dir(&entry);
    let _cargo_lock = hold_cargo_lock(&target.join("debug").join(".cargo-lock"));

    let err = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .expect_err("must refuse when profile lock exists");
    assert!(format!("{err}").contains(".cargo-lock"));
    assert!(entry.exists(), "entry must survive a refusal");
}

#[test]
fn second_run_is_a_no_op() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug").join("deps");
    let older = parent.join("libfoo-aaaaaaaaaaaaa.rlib");
    let newer = parent.join("libfoo-bbbbbbbbbbbbb.rlib");
    touch(&older);
    touch(&newer);
    set_mtime(&older, 1_700_000_000);
    set_mtime(&newer, 1_700_000_500);

    let _ = prune_target(&PruneTargetOptions {
        target_dir: target.clone(),
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();
    let second = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: false,
    })
    .unwrap();
    assert_eq!(second.scanned, 1);
    assert_eq!(second.kept, 1);
    assert_eq!(second.deleted, 0);
}

// -----------------------------------------------------------------
// Aggressive --keep-latest mode (issue #316). The bucket key drops
// from `(parent, prefix)` to `prefix`; the winning hash family is
// preserved across all subdirs. Recency rank prefers cargo's own
// `.fingerprint/<prefix>-<hash>/invoked.timestamp` mtime over the
// entry's own mtime — see entry_recency.
// -----------------------------------------------------------------

#[test]
fn keep_latest_drops_old_hash_family_across_subdirs() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    // Hash A is the older family; hash B is newer. Each lives in
    // deps/, .fingerprint/, build/.
    let deps_a = target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib");
    let fp_a = target.join("debug/.fingerprint/foo-aaaaaaaaaaaaa/invoked.timestamp");
    let build_a = target.join("debug/build/foo-aaaaaaaaaaaaa");
    let deps_b = target.join("debug/deps/libfoo-bbbbbbbbbbbbb.rlib");
    let fp_b = target.join("debug/.fingerprint/foo-bbbbbbbbbbbbb/invoked.timestamp");
    let build_b = target.join("debug/build/foo-bbbbbbbbbbbbb");
    touch(&deps_a);
    touch(&fp_a);
    touch_dir(&build_a);
    touch(&deps_b);
    touch(&fp_b);
    touch_dir(&build_b);

    // Pin the fingerprint timestamps so the ranker prefers B over A
    // (B is newer).
    set_mtime(&fp_a, 1_700_000_000);
    set_mtime(&fp_b, 1_700_000_500);
    // Set entry mtimes to the OPPOSITE order so we can prove the
    // ranker honored the fingerprint timestamps, not the entry
    // mtimes.
    set_mtime(&deps_a, 1_700_001_000);
    set_mtime(&deps_b, 1_700_000_001);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    // All six entries scanned. Family B (deps_b + fp_b + build_b)
    // survives; family A is gone.
    assert_eq!(report.scanned, 6);
    assert_eq!(report.kept, 3);
    assert_eq!(report.deleted, 3);
    assert!(deps_b.exists());
    assert!(fp_b.exists());
    assert!(build_b.exists());
    assert!(!deps_a.exists());
    assert!(!fp_a.exists());
    assert!(!build_a.exists());
    // Authoritative-source counter ticked up.
    assert!(
        report.keep_decisions_from_fingerprint > 0,
        "fingerprint mtime should drive the rank"
    );
}

#[test]
fn keep_latest_falls_back_to_entry_mtime_when_fingerprint_missing() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps_a = target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib");
    let deps_b = target.join("debug/deps/libfoo-bbbbbbbbbbbbb.rlib");
    touch(&deps_a);
    touch(&deps_b);
    // No .fingerprint/ dir at all → forced fallback to entry mtime.
    set_mtime(&deps_a, 1_700_000_000);
    set_mtime(&deps_b, 1_700_000_500);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    assert!(deps_b.exists(), "newer entry wins");
    assert!(!deps_a.exists());
    assert!(
        report.keep_decisions_from_mtime > 0,
        "fallback path should be reflected in the counter"
    );
    assert_eq!(report.keep_decisions_from_fingerprint, 0);
}

#[test]
fn keep_latest_keeps_one_family_when_only_one_hash_exists() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps = target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib");
    let fp = target.join("debug/.fingerprint/foo-aaaaaaaaaaaaa/invoked.timestamp");
    touch(&deps);
    touch(&fp);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();
    assert_eq!(report.scanned, 2);
    assert_eq!(report.kept, 2);
    assert_eq!(report.deleted, 0);
    assert!(deps.exists());
    assert!(fp.exists());
}

#[test]
fn keep_latest_respects_cargo_lock_guard() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps_a = target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib");
    let deps_b = target.join("debug/deps/libfoo-bbbbbbbbbbbbb.rlib");
    touch(&deps_a);
    touch(&deps_b);
    let _cargo_lock = hold_cargo_lock(&target.join(".cargo-lock"));

    let err = prune_target(&PruneTargetOptions {
        target_dir: target.clone(),
        dry_run: false,
        keep_latest: true,
    })
    .expect_err("--keep-latest must still refuse under an active lock");
    assert!(format!("{err}").contains(".cargo-lock"));
    // Neither hash family was touched.
    assert!(deps_a.exists());
    assert!(deps_b.exists());
}

#[test]
fn entry_recency_prefers_fingerprint_timestamp() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let deps_path = target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib");
    let fp_path = target.join("debug/.fingerprint/foo-aaaaaaaaaaaaa/invoked.timestamp");
    touch(&deps_path);
    touch(&fp_path);
    // Entry mtime is OLDER than fingerprint mtime — we expect the
    // ranker to pick the (newer) fingerprint.
    set_mtime(&deps_path, 1_700_000_000);
    set_mtime(&fp_path, 1_700_005_000);

    let entry = PruneTargetEntry {
        path: deps_path,
        prefix: "libfoo".to_string(),
        hash: "aaaaaaaaaaaaa".to_string(),
        size_bytes: 0,
        mtime_unix: 1_700_000_000,
        action: PruneAction::Keep,
    };
    let (ts, source) = entry_recency(&entry, &target);
    assert_eq!(ts, 1_700_005_000);
    assert_eq!(source, RecencySource::FingerprintInvokedTimestamp);
}

#[test]
fn entry_recency_falls_back_to_entry_mtime() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let entry = PruneTargetEntry {
        path: target.join("debug/deps/libfoo-aaaaaaaaaaaaa.rlib"),
        prefix: "libfoo".to_string(),
        hash: "aaaaaaaaaaaaa".to_string(),
        size_bytes: 0,
        // Note: the entry's own mtime field is the rank when no
        // fingerprint file exists on disk.
        mtime_unix: 1_700_000_000,
        action: PruneAction::Keep,
    };
    // No .fingerprint/ dir created.
    let (ts, source) = entry_recency(&entry, &target);
    assert_eq!(ts, 1_700_000_000);
    assert_eq!(source, RecencySource::EntryMtime);
}

#[test]
fn keep_latest_preserves_newest_incremental_session_with_base36_hashes() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();

    // Realistic Cargo layout: 16-char hex metadata hashes in deps/.fingerprint/build,
    // 13-char base36 hashes in incremental/ with s-* session subdirs.
    let deps_old = target.join("debug/deps/libfoo-0123456789abcdef.rlib");
    let fp_old = target.join("debug/.fingerprint/foo-0123456789abcdef/invoked.timestamp");
    let deps_new = target.join("debug/deps/libfoo-fedcba9876543210.rlib");
    let fp_new = target.join("debug/.fingerprint/foo-fedcba9876543210/invoked.timestamp");

    let inc_old_session =
        target.join("debug/incremental/foo-1oldbase36zzz/s-1000-aaaa-working/dep-graph.bin");
    let inc_new_session =
        target.join("debug/incremental/foo-2newbase36zzz/s-2000-bbbb-working/dep-graph.bin");

    touch(&deps_old);
    touch(&fp_old);
    touch(&deps_new);
    touch(&fp_new);
    touch(&inc_old_session);
    touch(&inc_new_session);

    set_mtime(&fp_old, 1_700_000_000);
    set_mtime(&fp_new, 1_700_000_500);
    set_mtime(&inc_old_session, 1_700_000_000);
    set_mtime(&inc_new_session, 1_700_000_600);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target.clone(),
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    assert_eq!(report.scanned, 6);
    assert_eq!(report.kept, 3);
    assert_eq!(report.deleted, 3);
    assert!(deps_new.exists(), "newest rlib must survive");
    assert!(fp_new.exists(), "newest fingerprint must survive");
    assert!(
        inc_new_session.exists(),
        "newest incremental session must survive even when base36 hash differs from hex hash"
    );
    assert!(!deps_old.exists());
    assert!(!fp_old.exists());
    assert!(!target.join("debug/incremental/foo-1oldbase36zzz").exists());
}

#[test]
fn keep_latest_prunes_triple_dirs_independently_without_clobbering_host_profiles() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();

    // Host debug profile (single generation, older than win/mac profiles so a
    // buggy global prefix bucket would delete it!).
    let host_deps = target.join("debug/deps/libfoo-1111111111111111.rlib");
    let host_fp = target.join("debug/.fingerprint/foo-1111111111111111/invoked.timestamp");
    touch(&host_deps);
    touch(&host_fp);
    set_mtime(&host_fp, 1_700_000_100);

    // Host release profile (single generation).
    let rel_deps = target.join("release/deps/libfoo-2222222222222222.rlib");
    let rel_fp = target.join("release/.fingerprint/foo-2222222222222222/invoked.timestamp");
    touch(&rel_deps);
    touch(&rel_fp);
    set_mtime(&rel_fp, 1_700_000_200);

    // Windows triple debug profile (two generations; fingerprint timestamp
    // disagrees with entry mtime to prove per-profile fingerprint lookup works).
    let win_old_deps =
        target.join("x86_64-pc-windows-msvc/debug/deps/libfoo-3333333333333333.rlib");
    let win_old_fp = target
        .join("x86_64-pc-windows-msvc/debug/.fingerprint/foo-3333333333333333/invoked.timestamp");
    let win_new_deps =
        target.join("x86_64-pc-windows-msvc/debug/deps/libfoo-4444444444444444.rlib");
    let win_new_fp = target
        .join("x86_64-pc-windows-msvc/debug/.fingerprint/foo-4444444444444444/invoked.timestamp");
    touch(&win_old_deps);
    touch(&win_old_fp);
    touch(&win_new_deps);
    touch(&win_new_fp);
    set_mtime(&win_old_fp, 1_700_000_300);
    set_mtime(&win_new_fp, 1_700_000_900);
    set_mtime(&win_old_deps, 1_700_005_000);
    set_mtime(&win_new_deps, 1_700_000_001);

    // macOS triple release profile (two generations).
    let mac_old_deps =
        target.join("aarch64-apple-darwin/release/deps/libfoo-5555555555555555.rlib");
    let mac_old_fp = target
        .join("aarch64-apple-darwin/release/.fingerprint/foo-5555555555555555/invoked.timestamp");
    let mac_new_deps =
        target.join("aarch64-apple-darwin/release/deps/libfoo-6666666666666666.rlib");
    let mac_new_fp = target
        .join("aarch64-apple-darwin/release/.fingerprint/foo-6666666666666666/invoked.timestamp");
    touch(&mac_old_deps);
    touch(&mac_old_fp);
    touch(&mac_new_deps);
    touch(&mac_new_fp);
    set_mtime(&mac_old_fp, 1_700_000_400);
    set_mtime(&mac_new_fp, 1_700_000_800);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    // Host debug + host release survive untouched!
    assert!(host_deps.exists(), "host debug must not be clobbered");
    assert!(host_fp.exists());
    assert!(rel_deps.exists(), "host release must not be clobbered");
    assert!(rel_fp.exists());

    // Windows triple kept newest via its own .fingerprint timestamp.
    assert!(win_new_deps.exists(), "newest windows triple artifact kept");
    assert!(win_new_fp.exists());
    assert!(
        !win_old_deps.exists(),
        "stale windows triple artifact pruned"
    );
    assert!(!win_old_fp.exists());

    // macOS triple kept newest.
    assert!(mac_new_deps.exists(), "newest macos triple artifact kept");
    assert!(mac_new_fp.exists());
    assert!(!mac_old_deps.exists(), "stale macos triple artifact pruned");
    assert!(!mac_old_fp.exists());

    assert_eq!(report.deleted, 4);
    assert_eq!(report.kept, 8);
    assert!(report.keep_decisions_from_fingerprint >= 8);
}

#[test]
fn keep_latest_prunes_dylint_and_cook_nested_roots() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();

    // target/dylint/target/<toolchain>/<profile>
    let dylint_old =
        target.join("dylint/target/nightly-2025-10-01/release/deps/liblint-aaaaaaaaaaaaa.rlib");
    let dylint_new =
        target.join("dylint/target/nightly-2025-10-01/release/deps/liblint-bbbbbbbbbbbbb.rlib");
    touch(&dylint_old);
    touch(&dylint_new);
    set_mtime(&dylint_old, 1_700_000_000);
    set_mtime(&dylint_new, 1_700_000_500);

    // target/dylint/target/<toolchain>/<triple>/<profile>
    let dylint_triple_old = target.join(
        "dylint/target/nightly-2025-10-01/x86_64-unknown-linux-gnu/debug/deps/liblint-ccccccccccccc.rlib",
    );
    let dylint_triple_new = target.join(
        "dylint/target/nightly-2025-10-01/x86_64-unknown-linux-gnu/debug/deps/liblint-ddddddddddddd.rlib",
    );
    touch(&dylint_triple_old);
    touch(&dylint_triple_new);
    set_mtime(&dylint_triple_old, 1_700_000_000);
    set_mtime(&dylint_triple_new, 1_700_000_500);

    // target/cook-123/<profile>
    let cook_old = target.join("cook-123/debug/deps/libdep-eeeeeeeeeeeee.rlib");
    let cook_new = target.join("cook-123/debug/deps/libdep-fffffffffffff.rlib");
    touch(&cook_old);
    touch(&cook_new);
    set_mtime(&cook_old, 1_700_000_000);
    set_mtime(&cook_new, 1_700_000_500);

    // target/cook-456/<triple>/<profile>
    let cook_triple_old =
        target.join("cook-456/x86_64-unknown-linux-gnu/release/deps/libdep-1111111111111.rlib");
    let cook_triple_new =
        target.join("cook-456/x86_64-unknown-linux-gnu/release/deps/libdep-2222222222222.rlib");
    touch(&cook_triple_old);
    touch(&cook_triple_new);
    set_mtime(&cook_triple_old, 1_700_000_000);
    set_mtime(&cook_triple_new, 1_700_000_500);

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    assert_eq!(report.scanned, 8);
    assert_eq!(report.kept, 4);
    assert_eq!(report.deleted, 4);
    assert!(!dylint_old.exists());
    assert!(dylint_new.exists());
    assert!(!dylint_triple_old.exists());
    assert!(dylint_triple_new.exists());
    assert!(!cook_old.exists());
    assert!(cook_new.exists());
    assert!(!cook_triple_old.exists());
    assert!(cook_triple_new.exists());
}

#[test]
fn never_traverses_or_deletes_symlinked_subdirectories() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().join("target");
    let external = temp.path().join("shared-dylint-libraries");
    let ext_old = external.join("debug/deps/libshared-aaaaaaaaaaaaa.rlib");
    let ext_new = external.join("debug/deps/libshared-bbbbbbbbbbbbb.rlib");
    touch(&ext_old);
    touch(&ext_new);
    set_mtime(&ext_old, 1_700_000_000);
    set_mtime(&ext_new, 1_700_000_500);

    // Create target/dylint/libraries as a symlink/junction to external,
    // and also a symlinked profile dir directly under target/.
    let dylint_dir = target.join("dylint");
    fs::create_dir_all(&dylint_dir).unwrap();
    let dylint_libs = dylint_dir.join("libraries");
    let linked_profile = target.join("linked-profile");

    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        for link in [&dylint_libs, &linked_profile] {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(&external)
                .status()
                .unwrap();
            assert!(status.success(), "create junction");
        }
    } else {
        crate::platform::fs::links::create(&external.to_string_lossy(), &dylint_libs, true)
            .unwrap();
        crate::platform::fs::links::create(&external.to_string_lossy(), &linked_profile, true)
            .unwrap();
    }

    let report = prune_target(&PruneTargetOptions {
        target_dir: target,
        dry_run: false,
        keep_latest: true,
    })
    .unwrap();

    assert_eq!(
        report.scanned, 0,
        "symlinks/junctions must never be scanned"
    );
    assert_eq!(report.deleted, 0);
    assert!(
        ext_old.exists(),
        "external file behind symlink must survive"
    );
    assert!(
        ext_new.exists(),
        "external file behind symlink must survive"
    );
}

#[test]
fn cooperative_abort_stops_between_deletions() {
    let temp = TemporaryDirectory::new().unwrap();
    let target = temp.path().to_path_buf();
    let parent = target.join("debug/deps");
    let a = parent.join("libfoo-aaaaaaaaaaaaa.rlib");
    let b = parent.join("libfoo-bbbbbbbbbbbbb.rlib");
    let c = parent.join("libfoo-ccccccccccccc.rlib");
    for f in [&a, &b, &c] {
        touch(f);
    }
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_100);
    set_mtime(&c, 1_700_000_200);

    // Stop after the scan finishes and before deleting the second entry.
    let checks = std::sync::atomic::AtomicUsize::new(0);
    let report = prune_target_until(
        &PruneTargetOptions {
            target_dir: target,
            dry_run: false,
            keep_latest: true,
        },
        &|| {
            // Call 1: start of inner; Call 2: scan_dir; Call 3: first delete;
            // Call 4: second delete -> abort!
            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3
        },
    )
    .unwrap();

    assert!(report.aborted, "pass must report cooperative abort");
    assert_eq!(report.deleted, 1, "only one entry deleted before abort");
    assert!(c.exists(), "newest entry must always survive");
    assert!(
        a.exists() || b.exists(),
        "second stale entry left untouched after abort"
    );
}
