//! RED -> GREEN tests for disk-pressure override (#4489 Spec §3 & Criterion #5,
//! #4227 indexed shortlist, hysteresis, <5% loud warning, race revalidation,
//! no-progress cooldown, and per-target locking).

use super::*;
use crate::cache_lib::build_active::BuildRootLease;
use crate::cache_lib::target_inventory::TargetInventory;
use std::cell::RefCell;

struct MutableDiskProbe {
    capacity: u64,
    free: RefCell<u64>,
    probe_calls: RefCell<usize>,
}

impl MutableDiskProbe {
    fn new(capacity: u64, initial_free: u64) -> Self {
        Self {
            capacity,
            free: RefCell::new(initial_free),
            probe_calls: RefCell::new(0),
        }
    }

    fn set_free(&self, free: u64) {
        *self.free.borrow_mut() = free;
    }
}

impl DiskFreeProbe for MutableDiskProbe {
    fn free_bytes(&self, _path: &Path) -> Option<u64> {
        let mut calls = self.probe_calls.borrow_mut();
        *calls += 1;
        Some(*self.free.borrow())
    }

    fn capacity_bytes(&self, _path: &Path) -> Option<u64> {
        Some(self.capacity)
    }
}

/// Probe whose reported free space rises dynamically whenever tracked target
/// directories are actually removed from disk (simulating real OS reclamation
/// so hysteresis stops strictly on ACTUAL probed free space!).
struct ReactiveDiskProbe {
    capacity: u64,
    base_free: u64,
    tracked_targets: Vec<(PathBuf, u64)>,
}

impl DiskFreeProbe for ReactiveDiskProbe {
    fn free_bytes(&self, _path: &Path) -> Option<u64> {
        let freed: u64 = self
            .tracked_targets
            .iter()
            .filter(|(p, _)| !p.exists())
            .map(|(_, bytes)| *bytes)
            .sum();
        Some(self.base_free.saturating_add(freed))
    }

    fn capacity_bytes(&self, _path: &Path) -> Option<u64> {
        Some(self.capacity)
    }
}

fn make_target(dev: &Path, name: &str) -> PathBuf {
    let ws = dev.join(name);
    let target = ws.join("target");
    std::fs::create_dir_all(target.join("debug")).unwrap();
    std::fs::write(ws.join("Cargo.toml"), b"[package]\nname = \"x\"\n").unwrap();
    std::fs::write(target.join("debug").join("artifact.rlib"), vec![0u8; 2048]).unwrap();
    // Some build has leased on this host before.
    drop(crate::cache_lib::artifact_lease::acquire_use(&target).expect("lease"));
    target
}

fn hold_cargo_lock(target: &Path) -> OwnedFileLock {
    let lock_path = target.join(".cargo-lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    try_lock_exclusive_owned(file).unwrap()
}

/// #4489 Acceptance Criterion #5 & #4227:
/// - Simulated 1 TiB volume at 8% free (< 10% trigger, hysteresis to 15%).
/// - Reclaims targets idle >= 1h purely from precomputed SQLite shortlist
///   (an unregistered on-disk target is NEVER touched, proving zero FS walk!).
/// - Stops as soon as ACTUAL probed free space reaches 15% (leaves remaining
///   candidates untouched once hysteresis target is satisfied!).
/// - A leased target (held `.cargo-lock`) is NEVER touched!
/// - Active host-wide `BuildRootLease` does NOT block pressure reclaim!
#[test]
fn pressure_below_10_percent_reclaims_from_shortlist_stops_at_15_percent_and_preserves_leased() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root.clone());

    // Hold host-wide BuildRootLease to prove Spec §0 & §3: target pressure
    // reclaim is NEVER deferred by host-wide build activity.
    let _host_lease = BuildRootLease::acquire(&paths).unwrap();

    let leased_target = make_target(&dev, "leased-oldest");
    let merged_target = make_target(&dev, "merged-first");
    let second_target = make_target(&dev, "second-reclaim");
    let spared_target = make_target(&dev, "spared-after-15pct");
    let fresh_target = make_target(&dev, "fresh-under-1h");
    // Unregistered on-disk target — must NOT be discovered/deleted on the
    // pressure path (proves zero filesystem walk).
    let unregistered_on_disk = make_target(&dev, "unregistered-not-in-db");

    let _cargo_guard = hold_cargo_lock(&leased_target);

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    // Leased target is merged & oldest, so it's #1 on shortlist, but MUST be skipped!
    inv.record_build(&leased_target, "vol-x", now - 20_000, 40 * GIB, true)
        .unwrap();
    inv.update_merge_evidence(&leased_target, true, Some("1111aaaa"), now)
        .unwrap();

    inv.record_build(&merged_target, "vol-x", now - 10_000, 40 * GIB, true)
        .unwrap();
    inv.update_merge_evidence(&merged_target, true, Some("2222bbbb"), now)
        .unwrap();

    inv.record_build(&second_target, "vol-x", now - 8_000, 40 * GIB, false)
        .unwrap();
    inv.record_build(&spared_target, "vol-x", now - 5_000, 40 * GIB, false)
        .unwrap();
    inv.record_build(&fresh_target, "vol-x", now - 1_800, 40 * GIB, false)
        .unwrap();

    // 1000 GiB capacity, 80 GiB free (8% < 10% trigger; 15% target = 150 GiB).
    // Removing 2 targets (40 GiB each) brings free to 160 GiB >= 150 GiB -> STOP!
    let disk = ReactiveDiskProbe {
        capacity: 1000 * GIB,
        base_free: 80 * GIB,
        tracked_targets: vec![
            (leased_target.clone(), 40 * GIB),
            (merged_target.clone(), 40 * GIB),
            (second_target.clone(), 40 * GIB),
            (spared_target.clone(), 40 * GIB),
        ],
    };

    let config = AutoGcConfig::default();
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };
    let log = root.join("logs/auto-gc.log");

    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-x",
        &dev,
        &config,
        &disk,
        &options,
        Some(&log),
        |_| {},
    );

    assert!(
        report.target_reached,
        "should reach 15% hysteresis target: {report:?}"
    );
    assert!(!report.critical_warning_emitted, "8% is not < 5%");
    assert_eq!(report.free_bytes_after, 160 * GIB);
    assert_eq!(
        report.removed_targets,
        vec![merged_target.clone(), second_target.clone()],
        "must remove in shortlist order and stop once 15% free is reached"
    );
    assert!(
        leased_target.exists(),
        "leased target must remain untouched"
    );
    assert!(
        spared_target.exists(),
        "candidate after 15% hysteresis target must be spared"
    );
    assert!(
        fresh_target.exists(),
        "target idle < 1h must never be touched"
    );
    assert!(
        unregistered_on_disk.exists(),
        "unregistered target on disk must remain untouched (zero FS walk on pressure path)"
    );
    assert!(report
        .skipped_targets
        .iter()
        .any(|(p, r)| p == &leased_target && r == "active_cargo_lock"));
}

/// #4227 Acceptance Criterion: a target that becomes active (acquires
/// `.cargo-lock` OR refreshes `last_build_unix`) between planning and reclaim
/// MUST be preserved!
#[test]
fn target_becoming_active_between_planning_and_reclaim_is_preserved() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root);

    let acquires_lock = make_target(&dev, "races-with-lock");
    let refreshes_build = make_target(&dev, "races-with-build-touch");
    let still_idle = make_target(&dev, "remains-idle");

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    inv.record_build(&acquires_lock, "vol-r", now - 10_000, 10 * GIB, false)
        .unwrap();
    inv.record_build(&refreshes_build, "vol-r", now - 9_000, 10 * GIB, false)
        .unwrap();
    inv.record_build(&still_idle, "vol-r", now - 8_000, 10 * GIB, false)
        .unwrap();

    let disk = ReactiveDiskProbe {
        capacity: 1000 * GIB,
        base_free: 60 * GIB,
        tracked_targets: vec![(still_idle.clone(), 100 * GIB)],
    };
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };

    let held_locks: RefCell<Vec<OwnedFileLock>> = RefCell::new(Vec::new());
    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-r",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        None,
        |candidate| {
            if candidate == acquires_lock {
                held_locks.borrow_mut().push(hold_cargo_lock(candidate));
            } else if candidate == refreshes_build {
                inv.record_build(candidate, "vol-r", now - 10, 10 * GIB, false)
                    .unwrap();
            }
        },
    );

    assert!(
        acquires_lock.exists(),
        "target that acquired .cargo-lock after shortlist query must be preserved"
    );
    assert!(
        refreshes_build.exists(),
        "target whose last_build_unix refreshed after shortlist query must be preserved"
    );
    assert!(
        !still_idle.exists(),
        "remaining idle target must still be reclaimed"
    );
    assert_eq!(report.removed_targets, vec![still_idle]);
    assert!(report
        .skipped_targets
        .iter()
        .any(|(p, r)| p == &acquires_lock && r == "active_cargo_lock"));
    assert!(report
        .skipped_targets
        .iter()
        .any(|(p, r)| p == &refreshes_build && r == "became_fresh"));
}

/// #4489 Spec §3 & #3815: simulated volume below 5% free MUST emit a loud
/// critical warning (`level=CRITICAL free_percent=<pct>`) AND still NEVER touch
/// a target with a live `.cargo-lock`!
#[test]
fn pressure_below_5_percent_emits_critical_warning_and_still_preserves_locked_target() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root.clone());

    let locked_target = make_target(&dev, "active-under-emergency");
    let _cargo_guard = hold_cargo_lock(&locked_target);

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    inv.record_build(&locked_target, "vol-crit", now - 50_000, 100 * GIB, true)
        .unwrap();

    // 3% free (30 GiB of 1000 GiB) -> below 5% emergency threshold!
    let disk = MutableDiskProbe::new(1000 * GIB, 30 * GIB);
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };
    let log = root.join("logs/auto-gc.log");

    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-crit",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        Some(&log),
        |_| {},
    );

    assert!(
        report.critical_warning_emitted,
        "volume at 3% free must emit critical warning"
    );
    assert!(
        locked_target.exists(),
        "locked target must NEVER be touched even under <5% emergency pressure"
    );
    let log_text = std::fs::read_to_string(&log).expect("read auto-gc.log");
    assert!(
        log_text.contains("level=CRITICAL") && log_text.contains("free_percent=3.00"),
        "expected CRITICAL free_percent warning in auto-gc.log, got:\n{log_text}"
    );
}

/// #4227 Acceptance Criterion: repeat pressure triggers respect the
/// no-progress cooldown after a zero-reclaim pass and per-volume in-flight lock.
#[test]
fn repeat_pressure_triggers_respect_no_progress_cooldown_and_in_flight_lock() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root.clone());

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    let disk = MutableDiskProbe::new(1000 * GIB, 70 * GIB);
    let log = root.join("logs/auto-gc.log");

    let make_opts = |ts: i64| PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: ts,
        cooldown_secs: 900,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };

    // First trigger: no eligible targets -> zero progress -> arms cooldown.
    let first = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-cd",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &make_opts(now),
        Some(&log),
        |_| {},
    );
    assert!(!first.skipped_cooldown);
    assert_eq!(first.reclaimed_bytes, 0);

    // Add a newly eligible target and trigger 60s later (inside 900s cooldown).
    let target = make_target(&dev, "later-target");
    inv.record_build(&target, "vol-cd", now - 10_000, 10 * GIB, false)
        .unwrap();

    let second = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-cd",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &make_opts(now + 60),
        Some(&log),
        |_| {},
    );
    assert!(
        second.skipped_cooldown,
        "repeat trigger inside cooldown window must back off"
    );
    assert!(target.exists(), "cooldown must prevent immediate re-run");

    // Hold per-volume in-flight lock after cooldown expires -> must skip cleanly.
    let held = try_volume_pressure_lock(&paths, "vol-cd").expect("acquire volume lock");
    let third = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-cd",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &make_opts(now + 1_000),
        Some(&log),
        |_| {},
    );
    assert!(third.skipped_in_flight);
    assert!(target.exists());
    drop(held);

    // After cooldown expires and lock is free, reclaim proceeds!
    disk.set_free(70 * GIB);
    let fourth = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-cd",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &make_opts(now + 1_000),
        Some(&log),
        |_| {},
    );
    assert!(!fourth.skipped_cooldown);
    assert!(!fourth.skipped_in_flight);
    assert!(
        !target.exists(),
        "reclaim must proceed once cooldown expires"
    );
}

#[test]
fn local_git_merge_evidence_requires_proven_ancestry_not_branch_name() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    std::fs::write(repo.join("a.txt"), "base\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-m", "initial"]);

    // Commit on main is an ancestor of main -> verified!
    let (verified_main, sha_main) =
        super::super::inventory_sync::verify_local_git_merge_evidence(&repo);
    assert!(verified_main, "commit on main must verify as ancestor");
    assert!(sha_main.is_some());

    // Branch named "merged-feature" with an unmerged commit MUST NOT verify!
    run_git(&["checkout", "-b", "merged-feature"]);
    std::fs::write(repo.join("b.txt"), "unmerged\n").unwrap();
    run_git(&["add", "b.txt"]);
    run_git(&["commit", "-m", "unmerged work"]);

    let (verified_unmerged, sha_unmerged) =
        super::super::inventory_sync::verify_local_git_merge_evidence(&repo);
    assert!(
        !verified_unmerged,
        "unmerged commit must stay merge_verified=false regardless of branch name"
    );
    assert!(sha_unmerged.is_some());
}

/// Probe with plenty of physical free space (50% of volume) but tight quota
/// headroom (`min(free_bytes, quota_headroom_bytes)` < 10% trigger) that rises
/// as tracked paths are removed (soldr#4579).
struct QuotaReactiveDiskProbe {
    capacity: u64,
    physical_free: u64,
    base_quota_headroom: u64,
    tracked_targets: Vec<(PathBuf, u64)>,
}

impl DiskFreeProbe for QuotaReactiveDiskProbe {
    fn free_bytes(&self, _path: &Path) -> Option<u64> {
        Some(self.physical_free)
    }

    fn capacity_bytes(&self, _path: &Path) -> Option<u64> {
        Some(self.capacity)
    }

    fn quota_headroom_bytes(&self, _path: &Path) -> Option<u64> {
        let freed: u64 = self
            .tracked_targets
            .iter()
            .filter(|(p, _)| !p.exists())
            .map(|(_, bytes)| *bytes)
            .sum();
        Some(self.base_quota_headroom.saturating_add(freed))
    }
}

/// soldr#4579: Quota headroom below trigger starts pressure reclaim even when
/// physical disk free space is healthy (50%), and stops once quota headroom
/// reaches the hysteresis target.
#[test]
fn quota_headroom_triggers_pressure_reclaim_even_with_healthy_physical_free() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root);

    let first = make_target(&dev, "quota-first");
    let second = make_target(&dev, "quota-second");

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    inv.record_build(&first, "vol-q", now - 10_000, 120 * GIB, false)
        .unwrap();
    inv.record_build(&second, "vol-q", now - 8_000, 120 * GIB, false)
        .unwrap();

    // 1000 GiB volume, 500 GiB physical free (50% healthy), but quota headroom
    // is only 60 GiB (< 100 GiB trigger; target = 150 GiB). Removing `first`
    // raises quota headroom to 180 GiB >= 150 GiB -> stops and spares `second`.
    let disk = QuotaReactiveDiskProbe {
        capacity: 1000 * GIB,
        physical_free: 500 * GIB,
        base_quota_headroom: 60 * GIB,
        tracked_targets: vec![(first.clone(), 120 * GIB), (second.clone(), 120 * GIB)],
    };
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };

    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-q",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        None,
        |_| {},
    );

    assert!(
        report.target_reached,
        "quota headroom should reach hysteresis target: {report:?}"
    );
    assert_eq!(report.free_bytes_before, 60 * GIB);
    assert_eq!(report.free_bytes_after, 180 * GIB);
    assert_eq!(report.removed_targets, vec![first]);
    assert!(
        second.exists(),
        "second target must be spared once quota headroom hits hysteresis target"
    );
}

/// soldr#4579: Pressure reclaim prunes older hash families in-place with
/// `keep_latest` while holding `.cargo-lock` before resorting to wholesale
/// removal, preserving the newest generation and never touching locked targets.
#[test]
fn pressure_keep_latest_trims_stale_generations_and_preserves_newest_and_locked() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let root = tmp.path().join(".soldr");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root);

    let make_multi_gen_target = |name: &str| {
        let target = make_target(&dev, name);
        let deps = target.join("debug").join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let older = deps.join("libdemo-1111111111111111.rlib");
        let newer = deps.join("libdemo-2222222222222222.rlib");
        std::fs::write(&older, vec![1u8; 8192]).unwrap();
        std::fs::write(&newer, vec![2u8; 4096]).unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(7200);
        kernal_api::fs::set_file_mtime(
            &older,
            kernal_api::fs::FileTime::from_system_time(old_time),
        )
        .unwrap();
        (target, older, newer)
    };

    let (locked_target, locked_old, locked_new) = make_multi_gen_target("locked-multi");
    let (idle_target, idle_old, idle_new) = make_multi_gen_target("idle-multi");
    let _lock_guard = hold_cargo_lock(&locked_target);

    let inv = TargetInventory::open_in_memory().unwrap();
    let now = 1_800_000_000_i64;
    inv.record_build(&locked_target, "vol-kl", now - 20_000, 20 * GIB, false)
        .unwrap();
    inv.record_build(&idle_target, "vol-kl", now - 10_000, 20 * GIB, false)
        .unwrap();

    // Once `idle_old` is pruned by keep_latest, free space rises above 15%.
    let disk = ReactiveDiskProbe {
        capacity: 1000 * GIB,
        base_free: 80 * GIB,
        tracked_targets: vec![(idle_old.clone(), 100 * GIB)],
    };
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };

    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-kl",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        None,
        |_| {},
    );

    assert!(report.target_reached, "expected target reached: {report:?}");
    assert_eq!(report.pruned_targets, vec![idle_target.clone()]);
    assert!(
        report.removed_targets.is_empty(),
        "keep-latest trim should avoid wholesale deletion: {report:?}"
    );
    assert!(
        idle_target.exists(),
        "target dir must remain after keep-latest"
    );
    assert!(!idle_old.exists(), "older hash generation must be pruned");
    assert!(idle_new.exists(), "newest hash generation must be kept");
    assert!(
        locked_old.exists() && locked_new.exists(),
        "locked target must never be pruned or removed"
    );
    assert!(report
        .skipped_targets
        .iter()
        .any(|(p, r)| p == &locked_target && r == "active_cargo_lock"));
}

/// With a daemon owning the registry, a build lands between the listing and the
/// removal.
#[test]
fn pressure_keeps_a_target_built_after_the_daemon_listed_it() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let target = make_target(&temp.path().join("dev"), "app");
    let now = 1_800_000_000_i64;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let listed = target.clone();
    let volume = volume_key_or_empty(&target);
    let inventory =
        pressure_inventory_from_daemon(std::slice::from_ref(&volume), &OneVolume, now, move || {
            let first = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            Ok(vec![crate::cache_lib::target_registry::TargetRow {
                path: listed.clone(),
                last_used: if first { now - 10 * 86_400 } else { now },
            }])
        })
        .expect("inventory");
    let entry = inventory.list().unwrap().remove(0);
    let reread = inventory.get(&entry.path).unwrap().unwrap();
    assert_eq!(reread.last_build_unix, now, "kept the stale row");
}

/// The row is read again with the Cargo lock held.
#[test]
fn pressure_rereads_the_row_with_the_cargo_lock_held() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = temp.path().join("dev");
    let target = make_target(&dev, "app");
    std::fs::write(target.join("debug/.cargo-lock"), b"").unwrap();
    let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
    std::fs::create_dir_all(&paths.root).unwrap();
    let now = 1_800_000_000_i64;
    let mut inventory = TargetInventory::open_in_memory().unwrap();
    inventory
        .record_build(&target, "vol-x", now - 10_000, GIB, false)
        .unwrap();
    let held = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = held.clone();
    inventory.set_recheck(move |copy, path| {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join("debug/.cargo-lock"))
            .unwrap();
        seen.lock()
            .unwrap()
            .push(try_lock_exclusive_owned(file).is_err());
        // A build finished while the lock probe walked the tree.
        copy.record_build(path, "vol-x", now, 0, false).unwrap();
    });
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };
    let disk = MutableDiskProbe::new(1000 * GIB, 80 * GIB);
    let report = reclaim_volume_from_shortlist(
        &paths,
        &inventory,
        "vol-x",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        None,
        |_| {},
    );
    assert!(target.exists(), "{report:?}");
    assert_eq!(*held.lock().unwrap(), vec![true]);
}

/// Every path is on the one volume it was keyed by at listing.
struct OneVolume;

impl VolumeProbe for OneVolume {
    fn volume_key(&self, path: &Path) -> Option<String> {
        Some(volume_key_or_empty(path))
    }
}

#[test]
fn pressure_gc_keeps_a_target_that_a_living_build_has_leased() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let paths = SoldrPaths::with_root(tmp.path().join(".soldr"));
    std::fs::create_dir_all(&paths.root).unwrap();
    let target = make_target(&dev, "leased-elsewhere");
    let now = 1_800_000_000_i64;
    let inv = TargetInventory::open_in_memory().unwrap();
    inv.record_build(&target, "vol-l", now - 10_000, 40 * GIB, false)
        .unwrap();
    // A build of another root, with no file of its own open in the target.
    let other = SoldrPaths::with_root(tmp.path().join("other"));
    let build = crate::cache_lib::target_lease::TargetBuildLease::acquire(&other, &target).unwrap();
    let disk = ReactiveDiskProbe {
        capacity: 1000 * GIB,
        base_free: 80 * GIB,
        tracked_targets: vec![(target.clone(), 100 * GIB)],
    };
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: 0,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };
    let pass = || {
        reclaim_volume_from_shortlist(
            &paths,
            &inv,
            "vol-l",
            &dev,
            &AutoGcConfig::default(),
            &disk,
            &options,
            None,
            |_| {},
        )
    };

    let kept = pass();
    assert!(target.exists(), "{kept:?}");

    drop(build);
    let gone = pass();
    assert_eq!(gone.removed_targets, vec![target.clone()], "{gone:?}");
}

/// Under real pressure an old build that never ends is named, once per pass.
#[test]
fn pressure_gc_names_the_old_build_that_keeps_whole_targets() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let dev = tmp.path().join("dev");
    let paths = SoldrPaths::with_root(tmp.path().join(".soldr"));
    std::fs::create_dir_all(&paths.root).unwrap();
    let now = 1_800_000_000_i64;
    let inv = TargetInventory::open_in_memory().unwrap();
    for name in ["one", "two"] {
        let target = make_target(&dev, name);
        inv.record_build(&target, "vol-o", now - 10_000, 40 * GIB, false)
            .unwrap();
    }
    let _old = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 9).unwrap();
    let disk = ReactiveDiskProbe {
        capacity: 1000 * GIB,
        base_free: 80 * GIB,
        tracked_targets: Vec::new(),
    };
    let options = PressureOptions {
        min_age_secs: 3_600,
        dev_roots: vec![dev.clone()],
        now_unix: now,
        cooldown_secs: 0,
        budget: Duration::from_secs(30),
        exclude_tree: None,
    };
    let log = tmp.path().join("auto-gc.log");

    let report = reclaim_volume_from_shortlist(
        &paths,
        &inv,
        "vol-o",
        &dev,
        &AutoGcConfig::default(),
        &disk,
        &options,
        Some(&log),
        |_| {},
    );

    assert!(report.removed_targets.is_empty(), "{report:?}");
    let text = std::fs::read_to_string(&log).unwrap();
    let warnings: Vec<_> = text.lines().filter(|l| l.contains("level=WARN")).collect();
    assert_eq!(warnings.len(), 1, "{text}");
    assert!(warnings[0].contains("kept_whole_targets=2"), "{text}");
    assert!(warnings[0].contains("0000000000000009.lock"), "{text}");
}
