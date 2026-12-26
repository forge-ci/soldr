//! soldr#5310: offline reclaim leaves the root free between database steps.

use super::{with_inventory, Snapshot};
use crate::core::SoldrPaths;
use crate::daemon::lifecycle::RootOwnershipGuard;

fn root_is_free(paths: &SoldrPaths) -> bool {
    RootOwnershipGuard::try_acquire(paths)
        .expect("probe root")
        .is_some()
}

#[test]
fn a_snapshot_leaves_the_root_free_and_commits_what_was_reclaimed() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let target = temp.path().join("work/target");
    with_inventory(&paths, |inventory| {
        inventory
            .record_build(&target, "vol", 100, 7, false)
            .expect("record");
    })
    .expect("free root");

    let offline = Snapshot::take(&paths).expect("snapshot");
    assert!(root_is_free(&paths), "the deletions must run unlocked");
    offline.inventory.remove_entry(&target).expect("reclaim");
    offline.commit(&paths);

    let left = with_inventory(&paths, |inventory| inventory.list().expect("list"));
    assert_eq!(left, Some(Vec::new()));
}

#[test]
fn a_build_after_the_snapshot_is_seen_before_deleting() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let target = temp.path().join("work/target");
    let record = |at: i64| {
        with_inventory(&paths, |inventory| {
            inventory
                .record_build(&target, "vol", at, 7, false)
                .expect("record");
        })
        .expect("free root");
    };
    record(100);
    let offline = Snapshot::take(&paths).expect("snapshot");
    record(5_000);
    let seen = offline.inventory.get(&target).expect("get").expect("row");
    assert_eq!(seen.last_build_unix, 5_000);

    // With the root owned the check cannot be made, so the target looks fresh.
    let _daemon = RootOwnershipGuard::try_acquire(&paths)
        .expect("acquire")
        .expect("free root");
    let seen = offline.inventory.get(&target).expect("get").expect("row");
    assert!(seen.last_build_unix > 5_000, "{seen:?}");
}
