//! Unit tests for [`super`] (the event batcher). Lives in a sibling file
//! referenced via `#[path]` so `event_batcher.rs` stays under the 1000-LOC
//! ceiling.

use super::*;
use crate::daemon::db::{aggregate_session, list_builds, EventKind};
use kernal_api::fs::TemporaryDirectory as TempDir;
use kernal_api::rt::tokio::runtime::Builder;

fn sample_event(session: u64, krate: &str, dur_us: Option<u64>) -> Event {
    Event {
        ts_ms: 1_700_000_000_000,
        session_id: Some(session),
        kind: if dur_us.is_some() {
            EventKind::CompileEnd
        } else {
            EventKind::CompileStart
        },
        crate_name: Some(krate.into()),
        duration_us: dur_us,
        target_dir: Some("/t".into()),
        exit_code: None,
    }
}

// #1669 moved the write into `spawn_blocking`, so the batch is now moved
// out of the caller's buffer and handed back. The failure half of that
// contract is already covered by `failed_flush_retains_rows_for_retry`
// above (verified: it fails if the restore is removed); this pins the
// success half.
#[test]
fn successful_flush_clears_the_buffer() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");

        let mut buf = vec![
            sample_event(9, "one", None),
            sample_event(9, "two", Some(1_000)),
        ];
        let writer = WriterThread::spawn(path.clone(), Box::new(FnSink(write_batch)));
        flush_batch(&mut buf, &writer, &BatcherStats::default())
            .await
            .expect("flush");

        // Persistence itself is covered by
        // `batcher_persists_rows_after_flush`; what matters here is that
        // the buffer handed to `spawn_blocking` is not handed back on the
        // success path.
        assert!(buf.is_empty(), "a successful flush must drain the buffer");
    });
}

#[test]
fn batcher_persists_rows_after_flush() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        for i in 0..5 {
            batcher
                .record(sample_event(99, &format!("c{i}"), Some(1000 + i)))
                .await;
        }
        batcher.flush().await;
        let (count, slowest, name) = aggregate_session(
            &crate::cache_lib::state_store::DbPath::new(path.clone()),
            99,
        )
        .expect("agg");
        assert_eq!(count, 5);
        assert_eq!(slowest, Some(1004));
        assert_eq!(name.as_deref(), Some("c4"));
        batcher.shutdown().await;
        // Build list table is untouched by the batcher.
        assert!(list_builds(
            &crate::cache_lib::state_store::DbPath::new(path.clone()),
            10,
            None
        )
        .expect("list")
        .is_empty());
    });
}

fn session_start_event(session: u64) -> Event {
    Event {
        ts_ms: 1_700_000_000_000,
        session_id: Some(session),
        kind: EventKind::SessionStart,
        crate_name: None,
        duration_us: None,
        target_dir: None,
        exit_code: None,
    }
}

#[test]
fn session_aggregate_matches_db_aggregate_and_is_consumed_once() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        batcher.record(session_start_event(21)).await;
        for i in 0..4 {
            batcher
                .record(sample_event(21, &format!("s{i}"), None))
                .await;
            batcher
                .record(sample_event(21, &format!("s{i}"), Some(500 + i)))
                .await;
        }
        batcher.flush().await;

        let agg = batcher
            .take_session_aggregate(21)
            .expect("aggregate tracked from SessionStart");
        let in_memory = agg.finalize();
        let from_db = aggregate_session(
            &crate::cache_lib::state_store::DbPath::new(path.clone()),
            21,
        )
        .expect("db agg");
        assert_eq!(
            in_memory, from_db,
            "incremental rollup must mirror the scan"
        );
        assert_eq!(in_memory.0, 4);
        assert_eq!(in_memory.1, Some(503));
        assert_eq!(in_memory.2.as_deref(), Some("s3"));

        // Consumed: a second take falls back to the scan path.
        assert!(batcher.take_session_aggregate(21).is_none());
        batcher.shutdown().await;
    });
}

#[test]
fn session_aggregate_without_session_start_is_untrusted() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        // Daemon (re)started mid-build: compiles arrive without a
        // SessionStart. Earlier events may already be in the state DB, so
        // the incremental rollup must NOT claim authority.
        batcher.record(sample_event(33, "late", Some(9))).await;
        batcher.flush().await;
        assert!(
            batcher.take_session_aggregate(33).is_none(),
            "mid-session aggregates must force the state-DB-scan fallback"
        );
        batcher.shutdown().await;
    });
}

#[test]
fn session_end_event_does_not_resurrect_aggregate() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        batcher.record(session_start_event(55)).await;
        assert!(batcher.take_session_aggregate(55).is_some());
        // The finalizer records the SessionEnd terminator after the
        // take; it must not re-create a (now-stale) entry.
        batcher
            .record(Event {
                ts_ms: 1_700_000_000_500,
                session_id: Some(55),
                kind: EventKind::SessionEnd,
                crate_name: None,
                duration_us: None,
                target_dir: None,
                exit_code: Some(0),
            })
            .await;
        assert!(batcher.take_session_aggregate(55).is_none());
        batcher.shutdown().await;
    });
}

#[test]
fn batcher_batches_at_capacity_boundary() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        // Push more than MAX_BATCH_ROWS to force an auto-flush before
        // we explicitly call flush().
        for i in 0..(MAX_BATCH_ROWS + 7) {
            batcher
                .record(sample_event(7, &format!("c{i}"), Some(i as u64)))
                .await;
        }
        batcher.flush().await;
        let (count, _, _) =
            aggregate_session(&crate::cache_lib::state_store::DbPath::new(path.clone()), 7)
                .expect("agg");
        assert_eq!(count as usize, MAX_BATCH_ROWS + 7);
        batcher.shutdown().await;
    });
}

#[test]
fn failed_flush_retains_rows_for_retry() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");

        // soldr#2714: the subject is retention after a failed write, not
        // SQLite's OS-owned file-lock lifetime. Fail the first writer call
        // before it opens the database, then let the same batch retry
        // through the production writer. This has no sleep, retry budget,
        // delete/recreate, corruption, or reopen race on Windows.
        let fail_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let writer: BatchWriter = {
            let fail_once = Arc::clone(&fail_once);
            Box::new(FnSink(move |path: &Path, batch: &[Event]| {
                if fail_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(std::io::Error::other("injected first-write failure"));
                }
                write_batch(path, batch)
            }))
        };
        let batcher = EventBatcher::start_with_batch_writer(path.clone(), writer);
        batcher
            .record(sample_event(101, "retained", Some(7)))
            .await
            .expect("queue event");
        assert!(
            batcher.flush().await.is_err(),
            "the injected first-write failure must fail the flush"
        );
        batcher.flush().await.expect("retry flush");
        let (count, _, _) = aggregate_session(
            &crate::cache_lib::state_store::DbPath::new(path.clone()),
            101,
        )
        .expect("aggregate");
        assert_eq!(count, 1, "failed batch must be retried, not dropped");
        assert!(
            !fail_once.load(std::sync::atomic::Ordering::SeqCst),
            "the deterministic first-write seam must have been consumed"
        );
        batcher.shutdown().await.expect("shutdown");
    });
}

// soldr#3688: a permanently unwritable state DB must neither grow the
// buffer without bound nor retry the write on every insert.
#[test]
fn unwritable_state_db_keeps_buffer_bounded_and_backs_off() {
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer: BatchWriter = {
            let calls = Arc::clone(&calls);
            Box::new(FnSink(move |_path: &Path, _batch: &[Event]| {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(std::io::Error::other("state DB unwritable"))
            }))
        };
        let batcher = EventBatcher::start_with_batch_writer(path, writer);
        const PUSHED: usize = 10_000;
        for i in 0..PUSHED {
            batcher
                .record(sample_event(5, "c", Some(i as u64)))
                .await
                .expect("queue event");
        }
        assert!(batcher.flush().await.is_err(), "writes keep failing");
        let retained = batcher.retained_events();
        assert!(
            retained <= MAX_RETAINED_ROWS,
            "retained {retained} rows, cap is {MAX_RETAINED_ROWS}"
        );
        assert_eq!(
            batcher.dropped_events() as usize + retained,
            PUSHED,
            "every row is either retained or counted as dropped"
        );
        let attempts = calls.load(Ordering::SeqCst);
        assert!(
            attempts < 20,
            "{attempts} write attempts for {PUSHED} inserts: retries must back off"
        );
    });
}

// soldr#4344: under load each flush reopened `state.sqlite3`, so a burst
// of flushes became a convoy of SQLite connections asleep in the busy
// handler (11 `flush_batch` threads in one gdb dump). A burst of
// concurrent flushes must reuse one long-lived writer connection.
#[test]
fn burst_of_flushes_opens_at_most_one_state_db_connection() {
    let rt = Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        crate::daemon::db::ensure_initialized(&crate::cache_lib::state_store::DbPath::new(
            path.clone(),
        ))
        .expect("init");
        let batcher = EventBatcher::start(path.clone());
        const PRODUCERS: u64 = 16;
        let mut tasks = Vec::new();
        for p in 0..PRODUCERS {
            let batcher = batcher.clone();
            tasks.push(kernal_api::rt::tokio::spawn(async move {
                for i in 0..5 {
                    batcher
                        .record(sample_event(400, &format!("p{p}c{i}"), Some(i)))
                        .await
                        .expect("queue event");
                }
                batcher.flush().await.expect("flush");
            }));
        }
        for task in tasks {
            task.await.expect("producer");
        }
        batcher.flush().await.expect("final flush");
        let (count, _, _) = aggregate_session(
            &crate::cache_lib::state_store::DbPath::new(path.clone()),
            400,
        )
        .expect("aggregate");
        assert_eq!(count as u64, PRODUCERS * 5, "every row persisted");
        let opens = batcher.state_db_opens();
        assert_eq!(
            opens, 1,
            "{opens} state-DB connections opened for one burst of event writes"
        );
        batcher.shutdown().await.expect("shutdown");
    });
}

// soldr#4344: flushes queued behind an in-flight flush coalesce into one
// write instead of each starting another.
#[test]
fn flushes_queued_behind_an_in_flight_flush_coalesce_into_one_write() {
    let rt = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("state.sqlite3");
        let writes = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let writer: BatchWriter = {
            let writes = Arc::clone(&writes);
            Box::new(FnSink(move |_path: &Path, _batch: &[Event]| {
                if writes.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                }
                Ok(())
            }))
        };
        let batcher = EventBatcher::start_with_batch_writer(path, writer);
        batcher
            .record(sample_event(1, "first", Some(1)))
            .await
            .unwrap();
        let first = kernal_api::rt::tokio::spawn({
            let batcher = batcher.clone();
            async move { batcher.flush().await }
        });
        kernal_api::rt::tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();
        let mut queued = Vec::new();
        for i in 0..10 {
            batcher
                .record(sample_event(1, &format!("q{i}"), Some(i)))
                .await
                .unwrap();
            let batcher = batcher.clone();
            queued.push(kernal_api::rt::tokio::spawn(async move {
                batcher.flush().await
            }));
        }
        // Release only once all 10 rows and 10 flushes sit in the channel
        // behind the in-flight write. Waits on channel occupancy rather
        // than a fixed sleep, which raced on a loaded gate host.
        let deadline = Instant::now() + Duration::from_secs(60);
        while CHANNEL_CAPACITY - batcher.tx.capacity() < 20 {
            assert!(
                Instant::now() < deadline,
                "queued flushes never reached the batcher"
            );
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release_tx.send(()).unwrap();
        first.await.unwrap().expect("first flush");
        for flush in queued {
            flush.await.unwrap().expect("queued flush");
        }
        let total = writes.load(Ordering::SeqCst);
        assert_eq!(total, 2, "{total} writes: queued flushes must coalesce");
        batcher.shutdown().await.expect("shutdown");
    });
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn checkpoints_only_at_explicit_boundaries() {
    use soldr_platform::durability::DurabilityMode;

    if DurabilityMode::current() == DurabilityMode::Strict {
        return;
    }

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("events.sqlite3");
    let wal = dir.path().join("events.sqlite3-wal");
    let conn = open_events_db(&path).unwrap();
    let sync: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    let autocheckpoint: i64 = conn
        .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
        .unwrap();
    assert_eq!((sync, autocheckpoint), (0, 0));
    drop(conn);

    let batcher = EventBatcher::start(path.clone());
    let large_name = "crate".repeat(500);
    for _ in 0..2_000 {
        batcher
            .record(sample_event(99, &large_name, Some(10)))
            .await;
    }
    batcher.flush().await.unwrap();

    // Cross the legacy 1,000-page auto-checkpoint threshold.
    assert!(std::fs::metadata(&wal).unwrap().len() > 4_096 * 1_000);
    // soldr#5081: PASSIVE checkpoint must succeed without blocking even while
    // a concurrent read transaction holds a WAL snapshot open.
    {
        let reader = open_events_db(&path).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let _count: i64 = reader
            .query_row("SELECT COUNT(*) FROM daemon_events", [], |r| r.get(0))
            .unwrap();
        batcher.checkpoint().await.unwrap();
        reader.execute_batch("COMMIT;").unwrap();
    }
    // With no reader open, a PASSIVE checkpoint flushes all WAL frames into
    // the main DB file so a subsequent read sees every row cleanly.
    batcher.checkpoint().await.unwrap();
    let check_conn = open_events_db(&path).unwrap();
    let (busy, log_frames, checkpointed): (i32, i32, i32) = check_conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(busy, 0);
    assert_eq!(checkpointed, log_frames);
    drop(check_conn);

    batcher.record(sample_event(99, "last", Some(20))).await;
    batcher.shutdown().await.unwrap();
    assert_eq!(
        aggregate_session(&crate::cache_lib::state_store::DbPath::new(path), 99)
            .unwrap()
            .0,
        2_001
    );
}
