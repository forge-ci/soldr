//! soldr#5310 review: offline reclaim deletes outside the root lock, so what it
//! checks before deleting has to be current.

use super::*;
use crate::cache_lib::target_inventory::TargetInventory;
use crate::daemon::lifecycle::RootOwnershipGuard;
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;
const STALE: u64 = 3 * 86_400;

struct Fixture {
    temp: kernal_api::fs::TemporaryDirectory,
    paths: SoldrPaths,
    now: i64,
}

impl Fixture {
    fn new() -> Self {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("root"));
        std::fs::create_dir_all(&paths.root).expect("root");
        std::fs::create_dir_all(temp.path().join("dev")).expect("dev");
        std::fs::write(
            paths.root.join("config.toml"),
            format!(
                "[gc]\nallowlist_roots = [{:?}]\n",
                temp.path().join("dev").display().to_string()
            ),
        )
        .expect("config");
        Self {
            temp,
            paths,
            now: 1_800_000_000,
        }
    }

    /// A cargo target whose files are all months old on disk.
    fn target(&self) -> PathBuf {
        let workspace = self.temp.path().join("dev/app");
        let target = workspace.join("target");
        std::fs::create_dir_all(target.join("debug")).expect("target");
        std::fs::write(workspace.join("Cargo.toml"), b"[package]\nname = \"x\"\n").expect("toml");
        let lock = target.join("debug/.cargo-lock");
        let artifact = target.join("debug/app.rlib");
        std::fs::write(&lock, b"").expect("lock");
        std::fs::write(&artifact, vec![0u8; 4096]).expect("artifact");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 86_400);
        let old = kernal_api::fs::FileTime::from_system_time(old);
        for path in [&artifact, &lock, &target.join("debug"), &target] {
            kernal_api::fs::set_file_mtime(path, old).expect("mtime");
        }
        target
    }

    fn persist(&self, step: impl FnOnce(&TargetInventory)) {
        super::super::offline_inventory::with_inventory(&self.paths, step).expect("free root");
    }

    fn log(&self) -> PathBuf {
        self.paths.root.join("logs/auto-gc.log")
    }
}

#[test]
fn a_private_root_used_after_the_snapshot_is_kept() {
    let fixture = Fixture::new();
    let private = fixture.temp.path().join("private");
    std::fs::create_dir_all(private.join("cache")).expect("private root");
    fixture.persist(|inventory| {
        inventory
            .record_private_root(&private, fixture.now - 10 * DAY, 1)
            .expect("record");
    });
    let offline =
        super::super::offline_inventory::Snapshot::take(&fixture.paths).expect("snapshot");
    fixture.persist(|inventory| {
        inventory
            .record_private_root(&private, fixture.now, 1)
            .expect("a build used it");
    });
    let mut report = StaleTargetsReport::default();
    reclaim_idle_private_roots(
        &fixture.paths,
        &offline.inventory,
        STALE,
        fixture.now,
        &fixture.log(),
        &mut report,
    );
    assert!(private.exists(), "{report:?}");
}

/// The freshness check must come after the Cargo lock: the lock probe walks the
/// tree, and a build that runs during the walk is seen only afterwards.
#[test]
fn freshness_is_checked_with_the_cargo_lock_held() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let mut inventory = TargetInventory::open_in_memory().expect("inventory");
    inventory
        .record_build(&target, "vol", fixture.now - 10 * DAY, 1, false)
        .expect("record");
    let locked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = locked.clone();
    inventory.set_recheck(move |_, path| {
        seen.lock().unwrap().push(cargo_lock_is_held(path));
    });
    let entry = inventory.list().expect("list").remove(0);
    let mut report = StaleTargetsReport::default();
    reclaim_one_stale_target(
        &inventory,
        &entry,
        &[],
        STALE,
        fixture.now,
        &fixture.log(),
        &mut report,
    );
    assert_eq!(*locked.lock().unwrap(), vec![true], "{report:?}");
}

fn cargo_lock_is_held(target: &Path) -> bool {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(target.join("debug/.cargo-lock"))
        .expect("lock file");
    kernal_api::platform::fs::try_lock_exclusive_owned(file).is_err()
}

/// A daemon that owns the root without serving it: the registry cannot be read,
/// so the directory mtime must not decide.
#[test]
fn nothing_is_deleted_when_the_registry_cannot_be_read() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let _daemon = RootOwnershipGuard::try_acquire(&fixture.paths)
        .expect("acquire")
        .expect("free root");
    let report =
        reclaim_stale_targets_and_private_roots(&fixture.paths, STALE, fixture.now, &fixture.log());
    assert!(target.exists(), "{report:?}");
}

#[test]
fn stale_deletions_run_without_the_root_lock() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let private = fixture.temp.path().join("private");
    std::fs::create_dir_all(private.join("cache")).expect("private root");
    fixture.persist(|inventory| {
        inventory
            .record_build(&target, "vol", fixture.now - 10 * DAY, 1, false)
            .expect("target");
        inventory
            .record_private_root(&private, fixture.now - 10 * DAY, 1)
            .expect("private");
    });
    let deleted = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = deleted.clone();
    let probe = fixture.paths.clone();
    let report = super::super::reclaim_remove::observe::with(
        move |_| {
            assert!(RootOwnershipGuard::try_acquire(&probe)
                .expect("probe")
                .is_some());
            seen.set(seen.get() + 1);
        },
        || {
            reclaim_stale_targets_and_private_roots(
                &fixture.paths,
                STALE,
                fixture.now,
                &fixture.log(),
            )
        },
    );
    assert_eq!(deleted.get(), 2, "{report:?}");
}
