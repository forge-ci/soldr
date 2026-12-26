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
        // Some build has leased on this host before.
        drop(crate::cache_lib::artifact_lease::acquire_use(temp.path()).expect("lease"));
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
        // Some build has leased on this host before.
        drop(crate::cache_lib::artifact_lease::acquire_use(&target).expect("lease"));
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
        &fixture.paths,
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

/// An idle private root whose size is not recorded, so reclaim walks it.
fn idle_private_root(fixture: &Fixture) -> (PathBuf, TargetInventory) {
    let private = fixture.temp.path().join("private");
    std::fs::create_dir_all(private.join("cache")).expect("private root");
    std::fs::write(private.join("state.sqlite3"), b"database").expect("database");
    let inventory = TargetInventory::open_in_memory().expect("inventory");
    inventory
        .record_private_root(&private, fixture.now - 10 * DAY, 0)
        .expect("record");
    (private, inventory)
}

fn reclaim_private(
    fixture: &Fixture,
    inventory: &TargetInventory,
    at: impl FnMut(&str) + 'static,
) -> StaleTargetsReport {
    let mut report = StaleTargetsReport::default();
    super::super::reclaim_remove::observe::with_steps(at, || {
        reclaim_idle_private_roots(
            &fixture.paths,
            inventory,
            STALE,
            fixture.now,
            &fixture.log(),
            &mut report,
        );
    });
    report
}

#[test]
fn a_build_starting_while_the_root_is_sized_keeps_it() {
    let fixture = Fixture::new();
    let (private, inventory) = idle_private_root(&fixture);
    let building = SoldrPaths::with_root(private.clone());
    let mut lease = None;
    let report = reclaim_private(&fixture, &inventory, move |step| {
        if step == "sizing" {
            lease = Some(
                crate::cache_lib::build_active::BuildActivityLease::acquire(&building, 1)
                    .expect("lease"),
            );
        }
        let _ = &lease;
    });
    assert!(private.join("state.sqlite3").exists(), "{report:?}");
}

/// A daemon that arrives during `step` and waits for the root as one does.
fn daemon_arriving_at(step: &'static str) {
    let fixture = Fixture::new();
    let (private, inventory) = idle_private_root(&fixture);
    let paths = SoldrPaths::with_root(private.clone());
    let daemon = std::rc::Rc::new(std::cell::RefCell::new(None));
    let started = daemon.clone();
    let report = reclaim_private(&fixture, &inventory, move |reached| {
        if reached != step {
            return;
        }
        let root = paths.clone();
        let thread = std::thread::spawn(move || {
            RootOwnershipGuard::acquire_with_grace(
                &root,
                std::time::Duration::from_secs(30),
                std::time::Duration::from_millis(5),
                || None,
            )
            .expect("root io")
        });
        // Until it owns the root or has said that it waits for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !thread.is_finished()
            && !crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&paths)
        {
            assert!(std::time::Instant::now() < deadline, "daemon never arrived");
            std::thread::yield_now();
        }
        *started.borrow_mut() = Some(thread);
    });
    let outcome = daemon
        .borrow_mut()
        .take()
        .map(std::thread::JoinHandle::join);
    assert!(
        matches!(
            outcome,
            Some(Ok(crate::daemon::lifecycle::RootAcquireOutcome::Acquired(
                _
            )))
        ),
        "the daemon got no root: {report:?}"
    );
    assert!(private.join("state.sqlite3").exists(), "{report:?}");
}

#[test]
fn a_daemon_arriving_while_the_root_is_sized_keeps_it() {
    daemon_arriving_at("sizing");
}

#[test]
fn a_daemon_arriving_at_the_commit_keeps_it() {
    daemon_arriving_at("committing");
}

/// Neither an older daemon nor a build can get in between the last check and
/// the rename.
#[test]
fn the_private_root_is_held_while_it_is_moved_aside() {
    let fixture = Fixture::new();
    let (private, inventory) = idle_private_root(&fixture);
    let paths = SoldrPaths::with_root(private.clone());
    let held = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = held.clone();
    let report = reclaim_private(&fixture, &inventory, move |step| {
        if step == "committing" {
            let root = RootOwnershipGuard::try_acquire(&paths)
                .expect("probe")
                .is_none();
            let builds = crate::cache_lib::build_active::MaintenanceLease::try_acquire(&paths)
                .expect("probe")
                .is_none();
            seen.set(Some((root, builds)));
        }
    });
    assert_eq!(held.get(), Some((true, true)), "{report:?}");
    assert!(!private.exists(), "{report:?}");
    assert_eq!(report.removed_private_roots, vec![private]);
}

/// A plain build refreshes no registry row; its lease is the trace it leaves.
#[test]
fn a_plain_build_keeps_its_private_root() {
    let fixture = Fixture::new();
    let (private, _) = idle_private_root(&fixture);
    let building = SoldrPaths::with_root(private.clone());
    drop(crate::cache_lib::build_active::BuildActivityLease::acquire(&building, 1).expect("lease"));
    // A lease is stamped by the real clock, so age the row by that one.
    let now = crate::cache_lib::target_inventory::current_unix_seconds().expect("clock");
    let inventory = TargetInventory::open_in_memory().expect("inventory");
    inventory
        .record_private_root(&private, now - 10 * DAY, 0)
        .expect("record");
    let mut report = StaleTargetsReport::default();
    reclaim_idle_private_roots(
        &fixture.paths,
        &inventory,
        STALE,
        now,
        &fixture.log(),
        &mut report,
    );
    assert!(private.exists(), "{report:?}");
}

/// With a daemon owning the registry, a build lands between the listing and the
/// removal.
#[test]
fn a_target_built_after_the_daemon_listed_it_is_kept() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let now = fixture.now;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let listed = target.clone();
    let inventory = inventory_from_daemon_rows(&[], now, move || {
        let first = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        Ok(vec![crate::cache_lib::target_registry::TargetRow {
            path: listed.clone(),
            last_used: if first { now - 10 * DAY } else { now },
        }])
    })
    .expect("inventory");
    let report =
        reclaim_stale_from_inventory(&fixture.paths, &inventory, &[], STALE, now, &fixture.log());
    assert!(target.exists(), "{report:?}");
}

#[test]
fn stale_gc_keeps_a_target_that_a_living_build_has_leased() {
    let fixture = Fixture::new();
    let target = fixture.target();
    fixture.persist(|inventory| {
        inventory
            .record_build(&target, "vol", fixture.now - 10 * DAY, 1, false)
            .expect("record");
    });
    // A build of another root, with no file of its own open in the target.
    let other = SoldrPaths::with_root(fixture.temp.path().join("other"));
    let build = crate::cache_lib::target_lease::TargetBuildLease::acquire(&other, &target)
        .expect("target lease");
    let pass = || {
        reclaim_stale_targets_and_private_roots(&fixture.paths, STALE, fixture.now, &fixture.log())
    };

    let kept = pass();
    assert!(target.exists(), "{kept:?}");

    drop(build);
    let gone = pass();
    assert!(!target.exists(), "{gone:?}");
}

/// A build takes its target lease before its build lease: only that shows.
#[test]
fn a_target_lease_below_a_private_root_keeps_it() {
    let fixture = Fixture::new();
    let (private, inventory) = idle_private_root(&fixture);
    let building = SoldrPaths::with_root(private.clone());
    let target = fixture.temp.path().join("elsewhere/target");
    let build = crate::cache_lib::target_lease::TargetBuildLease::acquire(&building, &target)
        .expect("target lease");

    let report = reclaim_private(&fixture, &inventory, |_| {});

    assert!(private.join("state.sqlite3").exists(), "{report:?}");
    drop(build);
}
