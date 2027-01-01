use super::*;
use crate::core::SoldrError;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

fn policy(stall_ms: u64) -> RustupHomeLockPolicy {
    RustupHomeLockPolicy {
        stall: Duration::from_millis(stall_ms),
        announce: Duration::from_millis(40),
    }
}

fn lock<T>(
    home: &Path,
    policy: RustupHomeLockPolicy,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, RustupHomeLockError>,
) -> Result<T, RustupHomeLockError> {
    with_rustup_home_lock_policy(home, "run a test", policy, operation)
}

/// Each thread opens its own file description, so threads contend exactly as
/// separate processes do.
#[test]
fn holders_never_overlap() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("rustup");
    let inside = Arc::new(AtomicUsize::new(0));
    let overlapped = Arc::new(AtomicBool::new(false));
    let workers: Vec<_> = (0..6)
        .map(|_| {
            let (home, inside, overlapped) = (home.clone(), inside.clone(), overlapped.clone());
            std::thread::spawn(move || {
                lock(&home, policy(60_000), |_guard| {
                    if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                        overlapped.store(true, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(15));
                    inside.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap().unwrap();
    }
    assert!(!overlapped.load(Ordering::SeqCst));
}

#[test]
fn lock_file_lives_inside_the_home_and_home_is_created() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("not-yet").join("rustup");
    lock(&home, policy(60_000), |guard| {
        assert!(guard.home().join(RUSTUP_HOME_LOCK_FILE).is_file());
        assert_eq!(guard.home(), std::fs::canonicalize(&home).unwrap());
        Ok(())
    })
    .unwrap();
    // The holder record is removed on release.
    assert!(!home.join(HOLDER_FILE).exists());
}

#[test]
fn nested_lock_on_the_same_thread_passes_through() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().to_path_buf();
    let value = lock(&home, policy(200), |_outer| {
        lock(&home, policy(200), |_inner| Ok(7))
    })
    .unwrap();
    assert_eq!(value, 7);
}

/// Hold the lock on another thread until `release` is set, optionally
/// refreshing the heartbeat like a progressing installer.
fn hold_until(
    home: &Path,
    release: &Arc<AtomicBool>,
    heartbeat: bool,
) -> (std::thread::JoinHandle<()>, Arc<AtomicBool>) {
    let holding = Arc::new(AtomicBool::new(false));
    let (home, release, is_holding) = (home.to_path_buf(), release.clone(), holding.clone());
    let handle = std::thread::spawn(move || {
        lock(&home, policy(60_000), |guard| {
            is_holding.store(true, Ordering::SeqCst);
            let holder = guard.home().join(HOLDER_FILE);
            while !release.load(Ordering::SeqCst) {
                if heartbeat {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&holder)
                        .unwrap();
                    file.set_modified(SystemTime::now()).unwrap();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        })
        .unwrap();
    });
    (handle, holding)
}

fn wait_until(flag: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !flag.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "holder never took the lock");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn waiter_fails_loudly_when_the_holder_shows_no_progress() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let (holder, holding) = hold_until(temp.path(), &release, false);
    wait_until(&holding);

    let error = lock(temp.path(), policy(150), |_guard| Ok(())).unwrap_err();
    release.store(true, Ordering::SeqCst);
    holder.join().unwrap();

    let RustupHomeLockError::Stalled { holder, .. } = &error else {
        panic!("expected Stalled, got {error:?}");
    };
    assert!(
        holder.contains(&format!("pid {}", std::process::id())),
        "{holder}"
    );
    assert!(holder.contains("run a test"), "{holder}");
    assert!(error.to_string().contains("no progress"), "{error}");
}

#[test]
fn waiter_outlasts_the_stall_limit_while_the_holder_heartbeats() {
    // Wide stall/heartbeat ratio (1500ms stall vs 10ms heartbeat, held for
    // 2200ms) so OS scheduler preemptions of several hundred ms cannot starve
    // heartbeats and trigger a false Stalled error (soldr#5668).
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let (holder, holding) = hold_until(temp.path(), &release, true);
    wait_until(&holding);

    let releaser = {
        let release = release.clone();
        std::thread::spawn(move || {
            // Well past the waiter's 1500 ms stall limit.
            std::thread::sleep(Duration::from_millis(2_200));
            release.store(true, Ordering::SeqCst);
        })
    };
    let waited = Instant::now();
    lock(temp.path(), policy(1_500), |_guard| Ok(())).unwrap();
    assert!(waited.elapsed() >= Duration::from_millis(1_500));
    releaser.join().unwrap();
    holder.join().unwrap();
}

/// Regression test for soldr#5006: when a progressing holder removes
/// `.soldr-rustup-home.holder` just before releasing the OS lock after the
/// waiter has already waited longer than `policy.stall`, the waiter must not
/// jump back to `started.elapsed()` and falsely report `Stalled`.
#[test]
fn waiter_survives_holder_record_removal_before_unlock_after_stall_limit() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().to_path_buf();
    let start_barrier = Arc::new(crate::platform::wait::Barrier::new(2));

    let holder = {
        let (home, start_barrier) = (home.clone(), start_barrier.clone());
        std::thread::spawn(move || {
            lock(&home, policy(60_000), |guard| {
                let holder_path = guard.home().join(HOLDER_FILE);
                start_barrier.wait_for(Duration::from_secs(30)).unwrap();

                // Heartbeat well past the waiter's 1500 ms stall limit so
                // `started.elapsed() > stall` while the waiter observes fresh
                // heartbeats with wide preemption headroom (soldr#5668).
                let phase1 = Instant::now();
                while phase1.elapsed() < Duration::from_millis(1_800) {
                    let file = std::fs::OpenOptions::new()
                        .write(true)
                        .open(&holder_path)
                        .unwrap();
                    file.set_modified(SystemTime::now()).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                }

                // Final heartbeat, then simulate Held::drop removing `.holder`
                // while the OS flock is still held for several announce ticks
                // (200 ms = 5 * 40 ms announce, well under the 1500 ms stall).
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&holder_path)
                    .unwrap();
                file.set_modified(SystemTime::now()).unwrap();
                drop(file);
                std::fs::remove_file(&holder_path).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            })
            .unwrap();
        })
    };

    start_barrier.wait_for(Duration::from_secs(30)).unwrap();
    lock(&home, policy(1_500), |_guard| Ok(())).unwrap();
    holder.join().unwrap();
}

/// Companion check for soldr#5006: a holder that takes the OS flock without
/// ever writing `.soldr-rustup-home.holder` must still time out as `Stalled`.
#[test]
fn waiter_stalls_when_holder_never_writes_holder_record() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().to_path_buf();
    let lock_path = rustup_home_lock_path(&home);
    let locked_barrier = Arc::new(crate::platform::wait::Barrier::new(2));
    let release = Arc::new(AtomicBool::new(false));

    let holder = {
        let (lock_path, locked_barrier, release) =
            (lock_path.clone(), locked_barrier.clone(), release.clone());
        std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .unwrap();
            kernal_api::fs_try_lock_exclusive(&file).unwrap();
            locked_barrier.wait_for(Duration::from_secs(30)).unwrap();
            while !release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = kernal_api::fs_unlock(&file);
        })
    };

    locked_barrier.wait_for(Duration::from_secs(30)).unwrap();
    assert!(!home.join(HOLDER_FILE).exists());

    let error = lock(&home, policy(150), |_guard| Ok(())).unwrap_err();
    release.store(true, Ordering::SeqCst);
    holder.join().unwrap();

    let RustupHomeLockError::Stalled { holder, .. } = &error else {
        panic!("expected Stalled, got {error:?}");
    };
    assert_eq!(holder, "an unidentified process");
}

#[test]
fn unusable_home_is_a_typed_error_not_an_unlocked_run() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let blocker = temp.path().join("file");
    std::fs::write(&blocker, b"not a directory").unwrap();
    let ran = AtomicBool::new(false);
    let error = lock(&blocker.join("rustup"), policy(200), |_guard| {
        ran.store(true, Ordering::SeqCst);
        Ok(())
    })
    .unwrap_err();
    assert!(
        matches!(error, RustupHomeLockError::Unavailable { .. }),
        "{error:?}"
    );
    assert!(!ran.load(Ordering::SeqCst));
}

#[test]
fn lock_error_converts_to_soldr_error_with_recovery_text() {
    let error: SoldrError = RustupHomeLockError::Stalled {
        path: PathBuf::from("/h/.soldr-rustup-home.lock"),
        holder: "pid 1".to_string(),
        idle_secs: 900,
        stall_secs: 600,
    }
    .into();
    let text = error.to_string();
    assert!(text.contains("pid 1") && text.contains("retry"), "{text}");
}

#[test]
fn try_lock_reports_busy_with_the_holder_and_does_not_run() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let (holder, holding) = hold_until(temp.path(), &release, false);
    wait_until(&holding);

    let ran = AtomicBool::new(false);
    let error = try_with_rustup_home_lock(temp.path(), "purge", |_guard| {
        ran.store(true, Ordering::SeqCst);
        Ok::<(), RustupHomeLockError>(())
    })
    .unwrap_err();
    release.store(true, Ordering::SeqCst);
    holder.join().unwrap();

    assert!(!ran.load(Ordering::SeqCst));
    let RustupHomeLockError::Busy { holder, .. } = &error else {
        panic!("expected Busy, got {error:?}");
    };
    assert!(holder.contains("run a test"), "{holder}");

    // Free again: the same call now runs.
    try_with_rustup_home_lock(temp.path(), "purge", |_guard| {
        Ok::<(), RustupHomeLockError>(())
    })
    .unwrap();
}

/// soldr#4839 follow-up: shared work learns that a mutation waits for it, and
/// every waiter is announced, not only the first.
#[test]
fn shared_work_sees_every_waiting_mutation() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path();
    let probe = MutationWaitProbe::new(home);
    assert!(!probe.is_waiting());
    for _round in 0..2 {
        let waiters = try_with_rustup_home_shared_lock(home, || {
            let waiters: Vec<_> = (0..2)
                .map(|_| {
                    let home = home.to_path_buf();
                    std::thread::spawn(move || lock(&home, policy(60_000), |_guard| Ok(())))
                })
                .collect();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !probe.is_waiting() {
                assert!(
                    Instant::now() < deadline,
                    "the waiter never announced itself"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            waiters
        })
        .unwrap();
        for waiter in waiters {
            waiter.join().unwrap().unwrap();
        }
        assert!(!probe.is_waiting(), "the announcement outlived the wait");
    }
    // The install that holds the home never yields to the ones behind it.
    lock(home, policy(60_000), |_guard| {
        assert!(MutationWaitProbe::new(home).waiting_file.is_none());
        Ok(())
    })
    .unwrap();
}

#[test]
fn shared_holds_coexist_and_yield_to_a_mutation() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    // Two shared holders at once.
    let nested = try_with_rustup_home_shared_lock(temp.path(), || {
        try_with_rustup_home_shared_lock(temp.path(), || 7)
    });
    assert!(matches!(nested, Ok(Ok(7))), "{nested:?}");

    // A mutation in another thread makes the home busy for shared work.
    let release = Arc::new(AtomicBool::new(false));
    let (holder, holding) = hold_until(temp.path(), &release, false);
    wait_until(&holding);
    let busy = try_with_rustup_home_shared_lock(temp.path(), || ());
    release.store(true, Ordering::SeqCst);
    holder.join().unwrap();
    assert!(
        matches!(busy, Err(RustupHomeLockError::Busy { .. })),
        "{busy:?}"
    );

    // The thread that holds the exclusive lock passes through.
    with_rustup_home_lock(temp.path(), "mutate", |_guard| {
        try_with_rustup_home_shared_lock(temp.path(), || ())
    })
    .unwrap();

    // A shared hold blocks a non-waiting mutation, and a missing home is
    // reported, not created.
    let blocked = try_with_rustup_home_shared_lock(temp.path(), || {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    try_with_rustup_home_lock(temp.path(), "purge", |_guard| {
                        Ok::<(), RustupHomeLockError>(())
                    })
                })
                .join()
                .unwrap()
        })
    })
    .unwrap();
    assert!(
        matches!(blocked, Err(RustupHomeLockError::Busy { .. })),
        "{blocked:?}"
    );
    let missing = temp.path().join("absent");
    assert!(try_with_rustup_home_shared_lock(&missing, || ()).is_err());
    assert!(!missing.exists());
}

#[test]
fn apply_held_lock_env_sets_canonical_home_and_matches_multi_entry_values() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home_a = temp.path().join("home-a");
    let home_b = temp.path().join("home-b");
    std::fs::create_dir_all(&home_b).unwrap();
    let canonical_b = std::fs::canonicalize(&home_b).unwrap();

    lock(&home_a, policy(60_000), |guard| {
        let mut cmd = std::process::Command::new("rustup");
        apply_held_lock_env(&mut cmd);
        let env_val = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("SOLDR_RUSTUP_HOME_LOCK_HELD"))
            .and_then(|(_, v)| v)
            .expect("SOLDR_RUSTUP_HOME_LOCK_HELD must be set while lock is held");
        assert!(inherited_env_value_matches(env_val, guard.home()));
        assert!(!inherited_env_value_matches(env_val, &canonical_b));

        let joined = std::env::join_paths([guard.home(), canonical_b.as_path()]).unwrap();
        assert!(inherited_env_value_matches(&joined, guard.home()));
        assert!(inherited_env_value_matches(&joined, &canonical_b));
        Ok(())
    })
    .unwrap();
}

#[test]
fn inherited_lock_passes_through_while_parent_holds_and_locks_when_stale() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let home = temp.path().join("rustup");
    let release = Arc::new(AtomicBool::new(false));
    let (holder, holding) = hold_until(&home, &release, false);
    wait_until(&holding);

    // Parent holds the lock: child with matching inherited marker passes through
    // instead of self-deadlocking.
    let val: Result<u32, RustupHomeLockError> =
        lock_and_run_inner(&home, "child", Some(policy(100)), |_| true, |_guard| Ok(42));
    assert_eq!(val.unwrap(), 42);

    release.store(true, Ordering::SeqCst);
    holder.join().unwrap();

    // Parent released the lock: stale inherited marker must still take the real lock
    // (observable because a sibling thread's try_lock returns Busy while inside).
    let sibling_blocked: Result<bool, RustupHomeLockError> = lock_and_run_inner(
        &home,
        "stale-child",
        Some(policy(100)),
        |_| true,
        |guard| {
            let locked_home = guard.home().to_path_buf();
            let busy = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        matches!(
                            try_with_rustup_home_lock(&locked_home, "probe", |_| {
                                Ok::<(), RustupHomeLockError>(())
                            }),
                            Err(RustupHomeLockError::Busy { .. })
                        )
                    })
                    .join()
                    .unwrap()
            });
            Ok(busy)
        },
    );
    assert!(
        sibling_blocked.unwrap(),
        "stale SOLDR_RUSTUP_HOME_LOCK_HELD must acquire the real lock when free"
    );
}
