//! soldr#5310: what a build did during the walk outranks what the walk found.

use super::*;
use crate::daemon::lifecycle::RootOwnershipGuard;

#[test]
fn a_build_during_the_walk_keeps_its_merge_reset() {
    let inventory = TargetInventory::open_in_memory().expect("inventory");
    let target = PathBuf::from("/work/app/target");
    inventory
        .record_build(&target, "vol", 100, 7, false)
        .expect("record");
    inventory
        .update_merge_evidence(&target, true, Some("aaaa"), 100)
        .expect("evidence");
    let before = inventory.list().expect("list");
    inventory
        .record_build(&target, "vol", 200, 7, false)
        .expect("build during the walk");
    let findings = Findings {
        evidence: vec![(target.clone(), true, Some("aaaa".to_string()))],
        ..Findings::default()
    };
    apply(&inventory, &before, &findings, 300);
    let entry = inventory.get(&target).expect("get").expect("row");
    assert!(!entry.merge_verified, "{entry:?}");
}

#[test]
fn the_walk_runs_without_the_root_lock() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let dev = temp.path().join("dev");
    std::fs::create_dir_all(&dev).expect("dev");
    std::fs::create_dir_all(&paths.root).expect("root");
    std::fs::write(
        paths.root.join("config.toml"),
        format!(
            "[gc]\nallowlist_roots = [{:?}]\n",
            dev.display().to_string()
        ),
    )
    .expect("config");
    let walked = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = walked.clone();
    let probe = paths.clone();
    super::super::reclaim_remove::observe::with(
        move |_| {
            assert!(RootOwnershipGuard::try_acquire(&probe)
                .expect("probe")
                .is_some());
            seen.set(seen.get() + 1);
        },
        || {
            crate::cli_runtime::drive_sync(
                reconcile_inventory_offline(&paths, 1_000),
                crate::platform::wait::PROBE,
            )
            .expect("drive")
        },
    );
    assert!(walked.get() > 0, "nothing was walked");
}
