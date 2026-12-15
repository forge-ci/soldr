//! Unit tests for `TargetInventory` (soldr#4227, soldr#4489 §4).

use super::*;

#[test]
fn pressure_shortlist_orders_merged_worktree_oldest_largest_without_fs_walk() {
    let inv = TargetInventory::open_in_memory().expect("in-memory inventory");
    let now = 1_800_000_000_i64;
    let two_hours_ago = now - 7_200;
    let four_hours_ago = now - 14_400;
    let thirty_mins_ago = now - 1_800;

    // Synthetic paths that do NOT exist on disk — proves the pressure query
    // runs purely in SQLite with zero filesystem walks or network access.
    let fresh = PathBuf::from("/nonexistent/vol-a/fresh/target");
    let other_vol = PathBuf::from("/nonexistent/vol-b/old/target");
    let primary_small = PathBuf::from("/nonexistent/vol-a/primary-small/target");
    let primary_large = PathBuf::from("/nonexistent/vol-a/primary-large/target");
    let primary_older = PathBuf::from("/nonexistent/vol-a/primary-older/target");
    let worktree_unmerged = PathBuf::from("/nonexistent/vol-a/wt-unmerged/target");
    let worktree_uncertain_merge = PathBuf::from("/nonexistent/vol-a/wt-uncertain/target");
    let worktree_merged = PathBuf::from("/nonexistent/vol-a/wt-merged/target");
    let primary_merged = PathBuf::from("/nonexistent/vol-a/primary-merged/target");

    // Too fresh (< 1h) — MUST be excluded even if linked worktree + merged!
    inv.record_build(&fresh, "vol-a", thirty_mins_ago, 9_000_000_000, true)
        .unwrap();
    inv.update_merge_evidence(&fresh, true, Some("aaaa1111"), now)
        .unwrap();

    // Wrong volume — MUST be excluded.
    inv.record_build(&other_vol, "vol-b", four_hours_ago, 9_000_000_000, true)
        .unwrap();

    // Eligible candidates on vol-a:
    inv.record_build(&primary_small, "vol-a", two_hours_ago, 500_000_000, false)
        .unwrap();
    inv.record_build(&primary_large, "vol-a", two_hours_ago, 2_000_000_000, false)
        .unwrap();
    inv.record_build(&primary_older, "vol-a", four_hours_ago, 300_000_000, false)
        .unwrap();
    inv.record_build(
        &worktree_unmerged,
        "vol-a",
        two_hours_ago,
        400_000_000,
        true,
    )
    .unwrap();
    inv.record_build(
        &worktree_uncertain_merge,
        "vol-a",
        four_hours_ago,
        100_000_000,
        true,
    )
    .unwrap();
    // Uncertain merge evidence (no commit SHA) MUST NOT receive merged boost!
    inv.update_merge_evidence(&worktree_uncertain_merge, true, None, now)
        .unwrap();
    assert!(
        !inv.get(&worktree_uncertain_merge)
            .unwrap()
            .unwrap()
            .merge_verified,
        "uncertain merge evidence without a source commit must stay merge_verified=0"
    );

    inv.record_build(&worktree_merged, "vol-a", two_hours_ago, 100_000_000, true)
        .unwrap();
    inv.update_merge_evidence(&worktree_merged, true, Some("deadbeef1234"), now)
        .unwrap();

    inv.record_build(&primary_merged, "vol-a", two_hours_ago, 900_000_000, false)
        .unwrap();
    inv.update_merge_evidence(&primary_merged, true, Some("cafebabe5678"), now)
        .unwrap();

    let shortlist = inv.query_pressure_shortlist("vol-a", now, 3_600).unwrap();
    let paths: Vec<PathBuf> = shortlist.into_iter().map(|e| e.path).collect();

    assert_eq!(
        paths,
        vec![
            // 1. merge_verified=1, is_linked_worktree=1
            worktree_merged,
            // 2. merge_verified=1, is_linked_worktree=0
            primary_merged,
            // 3. merge_verified=0, is_linked_worktree=1, oldest (4h)
            worktree_uncertain_merge,
            // 4. merge_verified=0, is_linked_worktree=1, newer (2h)
            worktree_unmerged,
            // 5. merge_verified=0, is_linked_worktree=0, oldest (4h)
            primary_older,
            // 6. merge_verified=0, is_linked_worktree=0, 2h, largest (2GB)
            primary_large,
            // 7. merge_verified=0, is_linked_worktree=0, 2h, smaller (500MB)
            primary_small,
        ],
        "pressure shortlist ordering must be merge_verified DESC, is_linked_worktree DESC, last_build_unix ASC, allocated_bytes DESC"
    );
}

#[test]
fn linked_worktree_alone_never_authorizes_reclaim_before_min_idle() {
    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    let wt = PathBuf::from("/nonexistent/wt/target");
    inv.record_build(&wt, "vol-a", now - 3_599, 5_000_000_000, true)
        .unwrap();
    inv.update_merge_evidence(&wt, true, Some("1234abcd"), now)
        .unwrap();

    assert!(
        inv.query_pressure_shortlist("vol-a", now, 3_600)
            .unwrap()
            .is_empty(),
        "linked worktree under min_idle_secs must never be eligible"
    );
    assert_eq!(
        inv.query_pressure_shortlist("vol-a", now + 1, 3_600)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn new_build_preserves_size_when_zero_and_invalidates_old_merge_evidence() {
    let inv = TargetInventory::open_in_memory().unwrap();
    let target = PathBuf::from("/nonexistent/repo/target");
    inv.record_build(&target, "vol-a", 1_000, 750_000_000, true)
        .unwrap();
    inv.update_merge_evidence(&target, true, Some("abc123"), 1_010)
        .unwrap();

    let before = inv.get(&target).unwrap().unwrap();
    assert!(before.merge_verified);
    assert_eq!(before.allocated_bytes, 750_000_000);

    // Subsequent build touch with allocated_bytes=0 preserves footprint and
    // clears merge_verified because checkout moved forward.
    inv.record_build(&target, "vol-a", 2_000, 0, true).unwrap();
    let after = inv.get(&target).unwrap().unwrap();
    assert_eq!(after.last_build_unix, 2_000);
    assert_eq!(after.allocated_bytes, 750_000_000);
    assert!(!after.merge_verified);
    assert_eq!(after.source_commit, None);

    // Explicit refresh_size updates allocated_bytes.
    assert!(inv.refresh_size(&target, 900_000_000, 2_050).unwrap());
    assert_eq!(
        inv.get(&target).unwrap().unwrap().allocated_bytes,
        900_000_000
    );
}

#[test]
fn stale_candidates_use_last_build_unix_threshold() {
    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    let three_days = 3 * 86_400;

    let stale = PathBuf::from("/nonexistent/stale/target");
    let almost_stale = PathBuf::from("/nonexistent/almost/target");

    inv.record_build(&stale, "vol-a", now - three_days - 60, 100, false)
        .unwrap();
    inv.record_build(
        &almost_stale,
        "vol-a",
        now - (2 * 86_400 + 23 * 3_600),
        100,
        false,
    )
    .unwrap();

    let candidates = inv.query_stale_candidates(now, three_days as u64).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].path, stale);
}

#[test]
fn private_soldr_root_registration_idle_query_and_inbox_drain() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home_root = temp.path().join("home-soldr");
    let db_path = home_root.join(TARGETS_DB_FILE);

    let now = 1_800_000_000_i64;
    let three_days = 3 * 86_400;
    let old_private = temp.path().join("repo/.git/private-cache");
    let fresh_private = temp.path().join("scratch/soldr-root");
    let spooled_private = temp.path().join("spooled/soldr-root");

    assert!(register_private_root_into_home(
        &home_root,
        &old_private,
        now - three_days - 60,
        20_000_000_000,
    ));
    assert!(register_private_root_into_home(
        &home_root,
        &fresh_private,
        now - 3_600,
        15_000_000_000,
    ));

    // Also exercise the busy-fallback spool + drain path.
    assert!(spool_private_root_inbox(
        &home_root,
        &spooled_private,
        now - three_days - 120,
        30_000_000_000,
    ));

    let inv = TargetInventory::open(&db_path).unwrap();
    assert_eq!(inv.drain_private_root_inbox(&home_root), 1);

    let idle = inv
        .query_idle_private_roots(now, three_days as u64)
        .unwrap();
    assert_eq!(idle.len(), 2);
    assert_eq!(idle[0].root_path, spooled_private);
    assert_eq!(idle[1].root_path, old_private);

    assert!(inv.remove_private_root(&old_private).unwrap());
    assert_eq!(inv.list_private_roots().unwrap().len(), 2);

    // SoldrPaths::with_root must never globally register.
    let synthetic = SoldrPaths::with_root(temp.path().join("synthetic"));
    assert!(!register_private_root_globally(&synthetic, now, 1234));
}

#[test]
fn pinned_target_detection_checks_target_and_workspace_root() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let ws = temp.path().join("proj");
    let target = ws.join("target");
    std::fs::create_dir_all(&target).unwrap();

    assert!(!is_pinned_target(&target));

    std::fs::write(target.join(GC_PIN_FILE), b"").unwrap();
    assert!(is_pinned_target(&target));
    std::fs::remove_file(target.join(GC_PIN_FILE)).unwrap();

    std::fs::write(ws.join(GC_PIN_FILE), b"").unwrap();
    assert!(is_pinned_target(&target));
}
