use super::*;
use crate::daemon::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
use kernal_api::fs::TemporaryDirectory as TempDir;

fn write_claim(
    dir: &std::path::Path,
    daemon: &running_process::broker::backend_handle::DaemonProcess,
) {
    use prost::Message as _;
    std::fs::create_dir_all(dir).expect("claim dir");
    let mut encoded = Vec::new();
    daemon
        .to_proto()
        .encode(&mut encoded)
        .expect("encode claim");
    std::fs::write(dir.join(BROKER_ROUTE_CLAIM_FILE), encoded).expect("write claim");
}

#[test]
fn another_generations_claim_is_found_and_named() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let daemon = crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
        .expect("daemon identity");
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);
    write_claim(
        &daemon_dir
            .join("generations")
            .join("soldr-daemon-0.9.25-abc"),
        &daemon,
    );

    let owners = recorded_generation_owners(&paths);
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].generation(), "soldr-daemon-0.9.25-abc");
    assert_eq!(owners[0].pid.get(), daemon.pid);

    let text = describe_unrecorded_owner(&paths, &owners, |_| true);
    assert!(text.contains(&format!("PID {}", daemon.pid)), "{text}");
    assert!(text.contains("soldr-daemon-0.9.25-abc"), "{text}");
    assert!(text.contains("SOLDR_CACHE_DIR"), "{text}");
    assert!(text.contains("soldr broker remove"), "{text}");
    assert!(text.contains("one daemon owns a root at a time"), "{text}");
    assert!(text.contains("root-owner.lock"), "{text}");
}

#[test]
fn dead_or_absent_claims_fall_back_to_the_hedged_message() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    assert!(recorded_generation_owners(&paths).is_empty());

    let none = describe_unrecorded_owner(&paths, &[], |_| true);
    assert!(none.contains("no daemon route claim"), "{none}");
    for remedy in ["SOLDR_CACHE_DIR", "root-owner.lock", "soldr status"] {
        assert!(none.contains(remedy), "{remedy}: {none}");
    }

    let dead = [GenerationOwner {
        slot: GenerationSlot::keyed("g").expect("keyed"),
        pid: ProcessId::try_from_raw(4_000_000).expect("pid"),
        exe: ExecutablePath::try_new(PathBuf::from("/x")).expect("exe"),
    }];
    let text = describe_unrecorded_owner(&paths, &dead, |_| false);
    assert!(text.contains("no daemon route claim"), "{text}");
    assert_eq!(
        probe_lock_state_with_holders(&paths, &dead, &[], |_| false),
        LockState::ReleasedDuringProbe
    );
}

/// soldr#4204: when `root-owner.lock` has live OS lock holders, name them
/// directly even when this route has no route claim yet.
#[test]
fn live_lock_holders_are_named_even_without_route_claim() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let holders = [crate::platform::process::inspect::ProcessHolder {
        pid: 1380152,
        exe: PathBuf::from("/home/u/.soldr/routes/soldr-daemon"),
    }];
    let text = describe_unrecorded_owner_with_holders(&paths, &[], &holders, |_| true);
    assert!(text.contains("PID 1380152"), "{text}");
    assert!(
        text.contains("/home/u/.soldr/routes/soldr-daemon"),
        "{text}"
    );
    assert!(!text.contains("no daemon route claim"), "{text}");
}

#[test]
fn unlocked_root_owner_lock_ignores_stale_generation_claims() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let daemon = crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
        .expect("daemon identity");
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);
    write_claim(
        &daemon_dir.join("generations").join("soldr-daemon-stale"),
        &daemon,
    );

    // Create and release `root-owner.lock` so it exists on disk unlocked.
    let guard = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&paths)
        .expect("acquire")
        .expect("lock acquired");
    assert_eq!(
        live_generation_owners(&paths).len(),
        1,
        "held root-owner.lock preserves matching live claim"
    );
    drop(guard);

    assert!(
        live_generation_owners(&paths).is_empty(),
        "unlocked root-owner.lock must ignore leftover claims even if the PID is still alive"
    );
}

#[test]
fn recycled_pid_with_mismatched_or_missing_executable_is_ignored() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let mut daemon =
        crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
            .expect("daemon identity");
    daemon.exe_path = PathBuf::from("/var/lib/obs-runner/dyn/forge-ci/s5/nonexistent/soldr-daemon");
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);
    write_claim(
        &daemon_dir.join("generations").join("soldr-daemon-recycled"),
        &daemon,
    );
    // Absent lock + nonexistent cross-slot exe must still be rejected.
    assert!(
        live_generation_owners(&paths).is_empty(),
        "a live PID whose executable differs from the claim is a recycled PID (absent lock)"
    );

    let _guard = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&paths)
        .expect("acquire")
        .expect("lock acquired");
    assert!(
        live_generation_owners(&paths).is_empty(),
        "a live PID whose executable differs from the claim is a recycled PID (held lock)"
    );
}

#[test]
fn unreadable_proc_exe_rejects_nonexistent_owner_image_but_accepts_existing_image() {
    let temp = TempDir::new().expect("tempdir");
    let missing = GenerationOwner {
        slot: GenerationSlot::keyed("soldr-daemon-foreign").expect("keyed"),
        pid: ProcessId::try_from_raw(5260).expect("pid"),
        exe: ExecutablePath::try_new(temp.path().join("does-not-exist/soldr-daemon")).expect("exe"),
    };
    assert!(
        !owner_is_live_with(&missing, |_| true, |_| None),
        "unreadable /proc/<pid>/exe must not treat a nonexistent cross-slot image as live"
    );

    let existing_exe = temp.path().join("soldr-daemon");
    std::fs::write(&existing_exe, b"bin").expect("write fake exe");
    let existing = GenerationOwner {
        slot: GenerationSlot::keyed("soldr-daemon-local").expect("keyed"),
        pid: ProcessId::try_from_raw(5260).expect("pid"),
        exe: ExecutablePath::try_new(existing_exe.clone()).expect("exe"),
    };
    assert!(
        owner_is_live_with(&existing, |_| true, |_| None),
        "when exe inspection is unavailable but recorded image exists, keep conservative liveness"
    );
    assert!(
        !owner_is_live_with(
            &existing,
            |_| true,
            |_| Some(PathBuf::from("/usr/bin/python3")),
        ),
        "when exe inspection succeeds and mismatches, reject even if recorded image exists"
    );
    let deleted_proc_exe = PathBuf::from(format!("{} (deleted)", existing_exe.display()));
    assert!(
        owner_is_live_with(&existing, |_| true, |_| Some(deleted_proc_exe.clone())),
        "unlinked live Linux binary with ` (deleted)` procfs suffix must still match"
    );
}

#[test]
fn prune_foreign_generation_claims_removes_only_other_generations() {
    let temp = TempDir::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let daemon = crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
        .expect("daemon identity");
    let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);

    write_claim(&daemon_dir, &daemon);
    write_claim(
        &daemon_dir
            .join("generations")
            .join("soldr-daemon-foreign-a"),
        &daemon,
    );
    write_claim(
        &daemon_dir.join("generations").join("soldr-daemon-own"),
        &daemon,
    );

    prune_foreign_generation_claims(&paths, Some("soldr-daemon-own"));

    assert!(!daemon_dir.join(BROKER_ROUTE_CLAIM_FILE).exists());
    assert!(!daemon_dir
        .join("generations")
        .join("soldr-daemon-foreign-a")
        .exists());
    assert!(daemon_dir
        .join("generations")
        .join("soldr-daemon-own")
        .join(BROKER_ROUTE_CLAIM_FILE)
        .is_file());
}

#[test]
fn probe_lock_state_does_not_mutate_untouched_root_and_detects_held_unidentified() {
    let temp = TempDir::new().expect("tempdir");
    let untouched = SoldrPaths::with_root(temp.path().join("untouched"));
    assert_eq!(
        probe_lock_state_with_holders(&untouched, &[], &[], |_| false),
        LockState::ReleasedDuringProbe
    );
    assert!(
        !untouched.root.exists(),
        "read-only lock state probe must not create untouched root directories"
    );

    let locked = SoldrPaths::with_root(temp.path().join("locked"));
    let _guard = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&locked)
        .expect("acquire lock")
        .expect("lock available");
    assert_eq!(
        probe_lock_state_with_holders(&locked, &[], &[], |_| false),
        LockState::HeldUnidentified
    );
}
