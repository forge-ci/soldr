//! Tests for [`crate::daemon::lifecycle::RootOwnershipGuard::acquire_with_grace`]:
//! the stop→relaunch grace window must wait out a lock held by an exiting
//! owner, but back off immediately when a live daemon serves the root.

use crate::core::SoldrPaths;
use crate::daemon::generation_key::set_generation_override;
use crate::daemon::lifecycle::{OfflineRootGuard, RootAcquireOutcome, RootOwnershipGuard};
use std::time::Duration;

const POLL: Duration = Duration::from_millis(20);

#[test]
fn different_broker_generations_cannot_hold_the_same_product_root() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    set_generation_override(Some("soldr-daemon-generation-a".into()));
    let a = RootOwnershipGuard::try_acquire(&paths)
        .unwrap()
        .expect("generation A acquires the single per-root lock");
    assert!(
        RootOwnershipGuard::try_acquire(&paths).unwrap().is_none(),
        "same generation must not acquire a held root"
    );
    set_generation_override(Some("soldr-daemon-generation-b".into()));
    assert!(
        RootOwnershipGuard::try_acquire(&paths).unwrap().is_none(),
        "generation B must not coexist with generation A on the same SOLDR_CACHE_DIR (soldr#4339)"
    );
    set_generation_override(None);
    assert!(
        RootOwnershipGuard::try_acquire(&paths).unwrap().is_none(),
        "unkeyed/legacy generation must not coexist with generation A either"
    );
    drop(a);
    set_generation_override(Some("soldr-daemon-generation-b".into()));
    let b = RootOwnershipGuard::try_acquire(&paths)
        .unwrap()
        .expect("generation B acquires once generation A releases the root");
    set_generation_override(None);
    drop(b);
}

/// The guard locks, and diagnostics name, one path: the per-root
/// `root-owner.lock` returned by `root_owner_lock_path` (soldr#4339).
#[test]
fn the_acquired_lock_is_the_one_named_by_root_owner_lock_path() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    set_generation_override(Some("soldr-daemon-generation-lock-path".into()));
    let lock = crate::daemon::lifecycle::root_owner_lock_path(&paths);
    assert_eq!(
        lock,
        crate::cache_lib::soldr_daemon_dir(&paths).join("root-owner.lock")
    );
    assert!(!lock.exists());
    let guard = RootOwnershipGuard::try_acquire(&paths)
        .unwrap()
        .expect("free per-root lock");
    assert!(lock.is_file(), "the guard must hold {}", lock.display());
    set_generation_override(None);
    drop(guard);
}

/// When another generation holds the per-root lock with a live recorded
/// claim, `acquire_with_grace` fails immediately instead of sitting out the
/// full exit-grace timeout (soldr#4339).
#[test]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn busy_lock_with_live_other_generation_fails_fast() {
    use prost::Message as _;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    set_generation_override(Some("soldr-daemon-generation-holder".into()));
    let _held = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("holder owns root");
    let claim = crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
        .expect("claim");
    let gen_dir = crate::cache_lib::soldr_daemon_dir(&paths)
        .join("generations")
        .join("soldr-daemon-generation-holder");
    std::fs::create_dir_all(&gen_dir).expect("gen dir");
    let mut encoded = Vec::new();
    claim.to_proto().encode(&mut encoded).expect("encode");
    std::fs::write(
        gen_dir.join(crate::daemon::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE),
        encoded,
    )
    .expect("write claim");

    set_generation_override(Some("soldr-daemon-generation-challenger".into()));
    let start = std::time::Instant::now();
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || None)
            .expect("io ok");
    set_generation_override(None);
    match outcome {
        RootAcquireOutcome::HeldByOtherGeneration(owner) => {
            assert_eq!(owner.generation(), "soldr-daemon-generation-holder");
            assert_eq!(owner.pid.get(), std::process::id());
        }
        _ => panic!("expected HeldByOtherGeneration"),
    }
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "must fail fast when another generation is live; waited {:?}",
        start.elapsed()
    );
}

#[test]
fn free_lock_is_acquired_without_waiting() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(5), POLL, || None)
            .expect("io ok");
    assert!(matches!(outcome, RootAcquireOutcome::Acquired(_)));
}

#[test]
fn busy_lock_with_a_serving_daemon_backs_off_immediately() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let _held = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("first acquisition wins");
    let start = std::time::Instant::now();
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || {
            Some(4242)
        })
        .expect("io ok");
    assert!(matches!(outcome, RootAcquireOutcome::AlreadyServing(4242)));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "a redundant spawn against a served root must not sit out the grace budget \
         (issue #1814); waited {:?}",
        start.elapsed()
    );
}

#[test]
fn busy_lock_released_within_budget_is_acquired() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let held = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("first acquisition wins");
    // Simulate the exiting previous owner: release the lock shortly
    // after the challenger starts waiting.
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
    });
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || None)
            .expect("io ok");
    handle.join().expect("releaser thread");
    assert!(
        matches!(outcome, RootAcquireOutcome::Acquired(_)),
        "the grace window must absorb a lock released mid-wait"
    );
}

#[test]
fn busy_lock_never_released_times_out_after_the_budget() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let _held = RootOwnershipGuard::try_acquire(&paths)
        .expect("io ok")
        .expect("first acquisition wins");
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_millis(200), POLL, || None)
            .expect("io ok");
    assert!(matches!(outcome, RootAcquireOutcome::TimedOut));
}

#[test]
fn acquire_with_grace_prunes_stale_foreign_claims_and_keeps_own_generation() {
    use prost::Message as _;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let claim = crate::daemon::backend_handle_adoption::current_daemon_process(&paths, Some(30))
        .expect("claim");
    let mut encoded = Vec::new();
    claim.to_proto().encode(&mut encoded).expect("encode");

    let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);
    let foreign_dir = daemon_dir.join("generations").join("soldr-daemon-stale-s5");
    let own_dir = daemon_dir.join("generations").join("soldr-daemon-own-s4");
    std::fs::create_dir_all(&foreign_dir).expect("foreign dir");
    std::fs::create_dir_all(&own_dir).expect("own dir");
    let claim_file = crate::daemon::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
    std::fs::write(foreign_dir.join(claim_file), &encoded).expect("write foreign claim");
    std::fs::write(own_dir.join(claim_file), &encoded).expect("write own claim");

    set_generation_override(Some("soldr-daemon-own-s4".into()));
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(5), POLL, || None)
            .expect("io ok");
    set_generation_override(None);

    assert!(matches!(outcome, RootAcquireOutcome::Acquired(_)));
    assert!(
        !foreign_dir.join(claim_file).exists(),
        "stale foreign claim must be pruned when exclusive root ownership is acquired"
    );
    assert!(
        own_dir.join(claim_file).is_file(),
        "own generation claim must remain intact for post-acquire occupancy check"
    );
}

/// A claim owned by a running process, as a recycled PID leaves behind.
fn write_live_claim(paths: &SoldrPaths, generation: &str) {
    use prost::Message as _;
    let claim = crate::daemon::backend_handle_adoption::current_daemon_process(paths, Some(30))
        .expect("claim");
    let dir = crate::cache_lib::soldr_daemon_dir(paths)
        .join("generations")
        .join(generation);
    std::fs::create_dir_all(&dir).expect("gen dir");
    let mut encoded = Vec::new();
    claim.to_proto().encode(&mut encoded).expect("encode");
    let claim_file = crate::daemon::backend_handle_adoption::BROKER_ROUTE_CLAIM_FILE;
    std::fs::write(dir.join(claim_file), encoded).expect("write claim");
}

/// soldr#5310: a command-line process holding the root for an offline write is
/// not a daemon. The starting daemon must wait for it rather than exit, which
/// costs one of the broker's three spawn attempts per 30 s.
#[test]
fn a_starting_daemon_waits_for_an_offline_holder() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    write_live_claim(&paths, "soldr-daemon-stale");
    let mut held = Some(
        OfflineRootGuard::try_acquire(&paths)
            .expect("io ok")
            .expect("offline holder"),
    );
    let mut probes = 0;
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || {
            probes += 1;
            if probes == 2 {
                held = None;
            }
            None
        })
        .expect("io ok");
    assert!(matches!(outcome, RootAcquireOutcome::Acquired(_)));
}

/// soldr#5310: once a daemon is waiting, no further command may take the root
/// ahead of it.
#[test]
fn offline_writers_give_way_to_a_waiting_daemon() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let mut held = Some(
        OfflineRootGuard::try_acquire(&paths)
            .expect("io ok")
            .expect("offline holder"),
    );
    let mut probes = 0;
    let mut newcomer_refused = None;
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || {
            probes += 1;
            if probes == 2 {
                assert!(OfflineRootGuard::daemon_is_waiting(&paths));
                held = None;
                newcomer_refused = Some(
                    OfflineRootGuard::try_acquire(&paths)
                        .expect("io ok")
                        .is_none(),
                );
            }
            None
        })
        .expect("io ok");
    assert_eq!(newcomer_refused, Some(true));
    assert!(matches!(outcome, RootAcquireOutcome::Acquired(_)));
    assert!(!OfflineRootGuard::daemon_is_waiting(&paths));
}

/// soldr#5310: a claim naming a recycled PID that this daemon's own route
/// reports as serving must not end the wait while a command holds the root.
#[test]
fn a_serving_report_does_not_end_the_wait_for_a_command() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let mut held = Some(
        OfflineRootGuard::try_acquire(&paths)
            .expect("io ok")
            .expect("offline holder"),
    );
    let mut probes = 0;
    let outcome =
        RootOwnershipGuard::acquire_with_grace(&paths, Duration::from_secs(30), POLL, || {
            probes += 1;
            if probes == 2 {
                held = None;
            }
            (probes < 2).then_some(4242)
        })
        .expect("io ok");
    assert!(matches!(outcome, RootAcquireOutcome::Acquired(_)));
}

/// soldr#5310: the first holder releases and a second one takes the root while
/// the daemon is reading the claims; the daemon goes on waiting.
#[test]
fn a_command_taking_over_during_the_claim_lookup_is_waited_for() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    write_live_claim(&paths, "soldr-daemon-stale");
    let mut first = RootOwnershipGuard::try_acquire(&paths).expect("io ok");
    assert!(first.is_some());
    let second = std::cell::RefCell::new(None);
    let mut probes = 0;
    let outcome = RootOwnershipGuard::acquire_with(
        &paths,
        Duration::from_secs(30),
        POLL,
        || {
            probes += 1;
            if probes == 2 {
                second.borrow_mut().take();
            }
            None
        },
        || {
            first.take()?;
            *second.borrow_mut() = Some(OfflineRootGuard::past_the_waiting_check(&paths));
            crate::daemon::other_generations::recorded_generation_owners(&paths).pop()
        },
    )
    .expect("io ok");
    assert!(
        matches!(outcome, RootAcquireOutcome::Acquired(_)),
        "gave up on a command-line holder"
    );
}

/// soldr#5310: the daemon announces after a command's waiting check and before
/// the command takes the root.
#[test]
fn a_daemon_announcing_while_the_marker_is_taken_is_given_way_to() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let announcing = paths.clone();
    let mut waiting = None;
    let taken = crate::daemon::test_point::with(
        move |point| {
            if point == "offline_marker_taken" {
                waiting = crate::daemon::lifecycle::root_offline::announce_waiting(&announcing);
            }
            let _ = &waiting;
        },
        || OfflineRootGuard::try_acquire(&paths).expect("io ok"),
    );
    assert!(taken.is_none(), "took the root past a waiting daemon");
}

/// soldr#5310: the command releases after the daemon's last attempt and before
/// it looks for a command again.
#[test]
fn a_command_releasing_before_the_last_probe_leaves_the_root_to_the_daemon() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    write_live_claim(&paths, "soldr-daemon-stale");
    let mut first = RootOwnershipGuard::try_acquire(&paths).expect("io ok");
    assert!(first.is_some());
    let second = std::rc::Rc::new(std::cell::RefCell::new(None));
    let releasing = second.clone();
    let outcome = crate::daemon::test_point::with(
        move |point| {
            if point == "second_probe" {
                releasing.borrow_mut().take();
            }
        },
        || {
            RootOwnershipGuard::acquire_with(
                &paths,
                Duration::from_secs(30),
                POLL,
                || None,
                || {
                    first.take()?;
                    *second.borrow_mut() = Some(OfflineRootGuard::past_the_waiting_check(&paths));
                    crate::daemon::other_generations::recorded_generation_owners(&paths).pop()
                },
            )
        },
    )
    .expect("io ok");
    assert!(
        matches!(outcome, RootAcquireOutcome::Acquired(_)),
        "reported a free root as held by another generation"
    );
}
