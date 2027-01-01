use super::*;
use crate::cache_lib::target_inventory::TargetInventory;

/// The stale tier shares the pressure tier's handling of read-only leftovers.
#[test]
fn a_read_only_directory_does_not_keep_a_stale_target() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
    std::fs::create_dir_all(&paths.root).unwrap();
    let target = temp.path().join("ws/target");
    let leftover = target.join("debug/leftover");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("file"), b"x").unwrap();
    let mut permissions = std::fs::metadata(&leftover).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&leftover, permissions).unwrap();
    let now = 1_800_000_000_i64;
    let inventory = TargetInventory::open_in_memory().unwrap();
    inventory
        .record_build(&target, "vol-x", now - 10 * 86_400, 4096, false)
        .unwrap();

    let report = reclaim_stale_from_inventory(
        &paths,
        &inventory,
        &[temp.path().to_path_buf()],
        86_400,
        now,
        &paths.root.join("logs/auto-gc.log"),
    );

    assert!(!target.exists(), "{:?}", report.skipped_targets);
}
