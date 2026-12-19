use super::*;
use std::sync::{Arc, Barrier};

#[test]
fn lease_is_single_winner_and_release_allows_next_generation() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    assert!(matches!(
        BrokerLease::acquire(&path),
        Err(BrokerLeaseError::Fenced)
    ));
    first.release();
    let second = BrokerLease::acquire(&path).unwrap();
    assert!(second.generation > first.generation);
}

#[test]
fn expired_row_is_taken_over_even_when_pid_is_live() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    let connection = open_database(&path).unwrap();
    connection
        .execute("UPDATE broker_lease SET expires_ms=0", [])
        .unwrap();
    drop(connection);
    let second = BrokerLease::acquire(&path).unwrap();
    assert!(second.generation > first.generation);
    assert!(matches!(first.check_fence(), Err(BrokerLeaseError::Fenced)));
    assert!(matches!(first.renew(), Err(BrokerLeaseError::Fenced)));
    assert!(matches!(
        first.publish_image(|| panic!("a fenced stager must not publish")),
        Err(BrokerLeaseError::Fenced)
    ));
    first.release();
    second
        .check_fence()
        .expect("a former holder cannot release its successor");
}

#[test]
fn slow_stager_can_publish_if_its_generation_is_still_current() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let image = temp.path().join("broker");
    let lease = BrokerLease::acquire(&path).unwrap();
    let connection = open_database(&path).unwrap();
    connection
        .execute("UPDATE broker_lease SET expires_ms=0", [])
        .unwrap();
    drop(connection);
    assert!(matches!(lease.check_fence(), Err(BrokerLeaseError::Fenced)));

    lease
        .publish_image(|| {
            // soldr#5082: SQLite write lock is NOT held across filesystem
            // I/O, so readers/inspectors succeed without SQLITE_BUSY while
            // the renewed lease still fences competing acquisitions.
            let mut inspector =
                crate::cache_lib::sqlite_open::open_read_write(&path, Duration::ZERO).unwrap();
            let tx = inspector
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("SQLite write lock must not be held during publish()");
            drop(tx);
            assert!(read_holder_summary(&path).is_some());
            assert!(matches!(
                BrokerLease::acquire_with_ceiling(&path, Duration::from_millis(50)),
                Err(BrokerLeaseError::Fenced)
            ));
            std::fs::write(&image, b"current")
        })
        .unwrap();
    assert_eq!(std::fs::read(image).unwrap(), b"current");
    let expires_ms: i64 = open_database(&path)
        .unwrap()
        .query_row("SELECT expires_ms FROM broker_lease", [], |row| row.get(0))
        .unwrap();
    assert!(expires_ms > 0);
}

#[test]
fn dead_owner_is_taken_over_before_expiry() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    let connection = open_database(&path).unwrap();
    connection
        .execute(
            "UPDATE broker_lease SET owner_pid=?1, expires_ms=?2",
            params![u32::MAX, unix_now_ms() + 60_000],
        )
        .unwrap();
    drop(connection);

    let second = BrokerLease::acquire(&path).expect("dead owner is immediately reclaimable");
    assert!(second.generation > first.generation);
}

#[test]
fn reused_pid_with_wrong_start_token_is_taken_over_before_expiry() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    let connection = open_database(&path).unwrap();
    connection
        .execute(
            "UPDATE broker_lease SET owner_start_token=?1, expires_ms=?2",
            params![
                current_process_start_token().saturating_add(1),
                unix_now_ms() + 60_000
            ],
        )
        .unwrap();
    drop(connection);

    let second = BrokerLease::acquire(&path).expect("reused PID is immediately reclaimable");
    assert!(second.generation > first.generation);
}

#[test]
fn concurrent_stampede_has_exactly_one_winner() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = Arc::new(temp.path().join("lease.sqlite3"));
    let barrier = Arc::new(Barrier::new(64));
    let threads: Vec<_> = (0..64)
        .map(|_| {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                BrokerLease::acquire_with_ceiling(&path, Duration::from_secs(2)).ok()
            })
        })
        .collect();
    let winners: Vec<_> = threads
        .into_iter()
        .filter_map(|thread| thread.join().unwrap())
        .collect();
    assert_eq!(winners.len(), 1);
}

#[test]
fn continuous_sqlite_busy_is_bounded_and_names_the_database() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    first.release();
    let mut blocker = open_database(&path).unwrap();
    let _transaction = blocker
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();

    let started = Instant::now();
    let error = BrokerLease::acquire_with_ceiling(&path, Duration::from_millis(40))
        .expect_err("a continuously locked database must fail loudly");
    assert!(started.elapsed() < Duration::from_secs(1));
    let BrokerLeaseError::Busy {
        path: reported,
        waited,
        ..
    } = error
    else {
        panic!("unexpected busy error: {error}");
    };
    assert_eq!(reported, path);
    assert_eq!(waited, Duration::from_millis(40));
}

#[test]
fn held_recovery_lock_respects_the_acquisition_deadline() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    std::fs::write(&path, b"this is not sqlite").unwrap();
    // Another contender is mid-recovery: the OS lock is held and never
    // released while this acquisition runs.
    let lock_path = temp.path().join("broker-lease-recovery.lock");
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    kernal_api::fs_lock_exclusive(&held).unwrap();

    let started = Instant::now();
    let error = BrokerLease::acquire_with_ceiling(&path, Duration::from_millis(200))
        .expect_err("corrupt state behind a held recovery lock must fail, not hang");
    // soldr#2478: recovery used to start its own five-second deadline,
    // so a 200 ms ceiling still waited ~5 s here. The caller's ceiling
    // is the whole wall-clock contract; 2 s leaves a 10x scheduler
    // margin over the ceiling while sitting far below the old overrun.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "acquisition overran its ceiling: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(error, BrokerLeaseError::Recovery { .. }),
        "unexpected error: {error}"
    );
}

/// soldr#2888: an already-spent ceiling must still buy one attempt.
///
/// `acquire_with_ceiling` starts its deadline before reading the process
/// start token, host identity and nonce. On a slow host that setup can
/// outlast a short ceiling, and the loop's first act was to return `Busy`
/// -- reporting that the database "never became readable" when nothing had
/// tried to read it.
///
/// windows-gnu hit exactly that: `held_recovery_lock_respects_the_
/// acquisition_deadline` got that `Busy` in place of its `Recovery`. That
/// reproduction is timing-dependent, which is no way to hold a contract, so
/// this one states it directly -- a zero ceiling is the same condition with
/// the race removed, and it must still surface the real error.
#[test]
fn an_expired_ceiling_still_buys_one_attempt() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    std::fs::write(&path, b"this is not sqlite").unwrap();

    let error = BrokerLease::acquire_with_ceiling(&path, Duration::ZERO)
        .expect_err("a corrupt database cannot be acquired");
    assert!(
        !matches!(error, BrokerLeaseError::Busy { .. }),
        concat!(
            "the ceiling preempted the first attempt, so the corruption ",
            "was never seen and the error describes a wait that never ",
            "happened: {}"
        ),
        error
    );
}

#[test]
fn corrupt_disposable_database_is_deleted_and_recreated() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    std::fs::write(&path, b"this is not sqlite").unwrap();

    let lease = BrokerLease::acquire(&path).expect("recover corrupt coordination state");
    assert_eq!(lease.generation, 1);
    lease
        .check_fence()
        .expect("replacement database is healthy");

    assert_eq!(std::fs::read(&path).unwrap()[..16], *b"SQLite format 3\0");
}

#[test]
fn incompatible_schema_is_deleted_and_recreated() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let connection = crate::cache_lib::sqlite_open::open_read_write(
        &path,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
    )
    .unwrap();
    connection
        .execute_batch("CREATE TABLE broker_lease(singleton INTEGER PRIMARY KEY);")
        .unwrap();
    drop(connection);

    let lease = BrokerLease::acquire(&path).expect("recover incompatible schema");
    lease.check_fence().expect("replacement schema is healthy");
    assert_eq!(std::fs::read(&path).unwrap()[..16], *b"SQLite format 3\0");
}

#[test]
fn renew_check_fence_and_publish_image_retry_transient_sqlite_busy() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let lease = BrokerLease::acquire(&path).expect("acquire lease");

    let hold_brief_write_lock = |db_path: &std::path::Path| {
        let db_path = db_path.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut conn = open_database(&db_path).expect("open holder connection");
            let lock = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("take immediate write lock");
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(60));
            drop(lock);
        });
        rx.recv().unwrap();
        handle
    };

    let holder = hold_brief_write_lock(&path);
    lease
        .renew()
        .expect("renew must retry transient SQLITE_BUSY beyond 10ms");
    holder.join().unwrap();

    let holder = hold_brief_write_lock(&path);
    lease
        .check_fence()
        .expect("check_fence must retry transient SQLITE_BUSY beyond 10ms");
    holder.join().unwrap();

    let holder = hold_brief_write_lock(&path);
    let mut published = 0usize;
    lease
        .publish_image(|| {
            published += 1;
            Ok(())
        })
        .expect("publish_image must retry transient SQLITE_BUSY beyond 10ms");
    holder.join().unwrap();
    assert_eq!(published, 1, "publish closure must run exactly once");
}

/// soldr#5150: an acquisition and the lease it produces reuse one
/// connection across renewals and fence checks instead of reopening the
/// database on every call.
#[test]
fn renewals_reuse_the_acquisition_connection() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let lease = BrokerLease::acquire(&path).unwrap();
    for _ in 0..5 {
        lease.renew().unwrap();
        lease.check_fence().unwrap();
    }
    assert_eq!(lease.connection_opens(), 1);

    lease.close_connection();
    lease.renew().unwrap();
    assert_eq!(lease.connection_opens(), 2, "a closed connection reopens");
}

/// soldr#5150: corruption recovery by another contender deletes and
/// recreates the file. A reused connection would keep renewing the dead
/// file's row; the identity check reopens and sees the new owner.
#[test]
fn a_replaced_database_file_is_reopened_and_fences_the_old_lease() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = temp.path().join("lease.sqlite3");
    let first = BrokerLease::acquire(&path).unwrap();
    first.renew().unwrap();

    // What `recover_corrupt_database` does: delete the database and its
    // sidecars, then the next contender creates a fresh file. Windows
    // refuses to delete a file a connection still holds open, so there the
    // held connection can never be orphaned and the lease stays valid.
    if std::fs::remove_file(&path).is_err() {
        first.renew().unwrap();
        return;
    }
    for suffix in ["-wal", "-shm"] {
        let file = PathBuf::from(format!("{}{suffix}", path.display()));
        if file.exists() {
            std::fs::remove_file(file).unwrap();
        }
    }
    let connection = open_database(&path).unwrap();
    connection
        .execute(
            "INSERT INTO broker_lease(singleton, generation, nonce, owner_pid, \
             owner_start_token, boot_id, acquired_ms, renewed_ms, expires_ms, attempt, \
             retry_after_ms) VALUES(1, 99, x'00', 1, 1, 'other-host', 0, 0, ?1, 1, 0)",
            params![unix_now_ms() + 60_000],
        )
        .unwrap();
    drop(connection);

    assert!(matches!(first.renew(), Err(BrokerLeaseError::Fenced)));
    assert!(matches!(first.check_fence(), Err(BrokerLeaseError::Fenced)));
}
