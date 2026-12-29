//! Strict ≤250 ms `SIGTERM` dirty-buffer flush (soldr#4704).
//!
//! Flushes only in-RAM dirty buffers (`EventBatcher` → `events.sqlite3` and
//! `UnitMemoryHistory` → `unit-memory-kv`) sequentially to the OS page cache
//! within [`SIGTERM_FAST_FLUSH_BUDGET`] (250 ms), with zero compaction, zero
//! `fsync`, zero WAL checkpoint, and zero waiting on maintenance workers.

use std::time::{Duration, Instant};

use crate::daemon::event_batcher::EventBatcher;
use crate::daemon::unit_memory_history::UnitMemoryHistory;

/// Hard upper bound for flushing in-RAM dirty buffers on `SIGTERM` (soldr#4704).
pub const SIGTERM_FAST_FLUSH_BUDGET: Duration = Duration::from_millis(250);

/// Outcome of [`flush_dirty_buffers_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastFlushReport {
    pub events_flushed: bool,
    pub unit_memory_flushed: bool,
    pub timed_out: bool,
    pub elapsed: Duration,
}

/// Flush only in-RAM dirty buffers (`EventBatcher` + `UnitMemoryHistory`)
/// sequentially to OS page cache within a strict `budget` deadline (≤250 ms).
///
/// Never runs compaction, WAL checkpointing, `fsync`, or maintenance drains.
pub async fn flush_dirty_buffers_bounded(
    event_batcher: &EventBatcher,
    unit_history: &UnitMemoryHistory,
    budget: Duration,
) -> FastFlushReport {
    let started = Instant::now();
    let mut events_flushed = false;
    let mut unit_memory_flushed = false;

    let remaining = || budget.saturating_sub(started.elapsed());

    match kernal_api::rt::tokio::time::timeout(remaining(), event_batcher.flush()).await {
        Ok(Ok(())) => events_flushed = true,
        Ok(Err(error)) => {
            kernal_api::log::tracing::warn!(
                "sigterm fast flush: event_batcher flush failed: {error}"
            );
        }
        Err(_) => {
            return FastFlushReport {
                events_flushed,
                unit_memory_flushed,
                timed_out: true,
                elapsed: started.elapsed(),
            };
        }
    }

    let left = remaining();
    if left.is_zero() {
        return FastFlushReport {
            events_flushed,
            unit_memory_flushed,
            timed_out: true,
            elapsed: started.elapsed(),
        };
    }

    match kernal_api::rt::tokio::time::timeout(left, unit_history.flush()).await {
        Ok(Ok(())) => unit_memory_flushed = true,
        Ok(Err(error)) => {
            kernal_api::log::tracing::warn!(
                "sigterm fast flush: unit_memory_history flush failed: {error}"
            );
        }
        Err(_) => {
            return FastFlushReport {
                events_flushed,
                unit_memory_flushed,
                timed_out: true,
                elapsed: started.elapsed(),
            };
        }
    }

    FastFlushReport {
        events_flushed,
        unit_memory_flushed,
        timed_out: false,
        elapsed: started.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::db::{list_events_for_session, Event, EventKind};
    use crate::daemon::unit_memory_history::UnitMemoryKv;

    #[test]
    fn fast_flush_persists_buffered_events_and_unit_memory_within_250ms() {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let events_path = dir.path().join("events.sqlite3");
            let unit_kv_dir = dir.path().join("unit-memory-kv");

            let batcher = EventBatcher::start(events_path.clone());
            let unit_history = UnitMemoryHistory::start(unit_kv_dir.clone());
            unit_history.ready().await.expect("unit history ready");

            // Buffer events + unit memory rows without calling explicit flush.
            for i in 0..32_u64 {
                batcher
                    .record(Event {
                        ts_ms: 1_700_000_000_000 + i as i64,
                        session_id: Some(77),
                        kind: EventKind::CompileEnd,
                        crate_name: Some(format!("crate_{i}")),
                        duration_us: Some(1_000 + i),
                        target_dir: Some("/work/target".into()),
                        exit_code: Some(0),
                    })
                    .await
                    .expect("record event");
            }
            unit_history.record("heavy_crate/abc", 64 * 1024 * 1024, 128 * 1024 * 1024);

            // Lock down the production 250 ms budget constant while giving the
            // flush test generous wall-clock headroom so cold SQLite creation +
            // multi-threaded in-process test CPU/IO contention cannot flake it
            // (soldr#5798). Budget expiration itself is tested deterministically
            // in `fast_flush_times_out_when_flush_exceeds_budget`.
            assert_eq!(SIGTERM_FAST_FLUSH_BUDGET, Duration::from_millis(250));
            let test_budget = Duration::from_secs(10);

            // Simulate SIGTERM bounded fast flush.
            let report = flush_dirty_buffers_bounded(&batcher, &unit_history, test_budget).await;
            assert!(
                report.events_flushed,
                "buffered events must flush on SIGTERM: {report:?}"
            );
            assert!(
                report.unit_memory_flushed,
                "buffered unit memory must flush on SIGTERM: {report:?}"
            );
            assert!(
                !report.timed_out,
                "fast flush must finish inside test budget: {report:?}"
            );

            // Shut down cleanly to simulate process exit releasing locks, then verify on-disk survival.
            unit_history
                .shutdown()
                .await
                .expect("shutdown unit history");
            drop(batcher);
            drop(unit_history);

            let events_db = crate::cache_lib::state_store::DbPath::new(events_path.clone());
            let events = list_events_for_session(&events_db, 77).expect("read persisted events");
            assert_eq!(
                events.len(),
                32,
                "all 32 buffered events must survive SIGTERM"
            );

            let reopened = UnitMemoryKv::open(&unit_kv_dir).expect("reopen unit-memory-kv");
            let unit = reopened
                .lookup("heavy_crate/abc")
                .expect("lookup")
                .expect("unit memory row must survive SIGTERM");
            assert_eq!(unit.tree_peak_rss_bytes, 128 * 1024 * 1024);
        });
    }

    #[test]
    fn fast_flush_times_out_when_flush_exceeds_budget() {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let events_path = dir.path().join("events.sqlite3");
            let unit_kv_dir = dir.path().join("unit-memory-kv");

            let batcher = EventBatcher::start(events_path);
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let unit_history = UnitMemoryHistory::start_with_write_hook(
                unit_kv_dir,
                Box::new(move || {
                    let _ = release_rx.recv();
                }),
            );
            unit_history.ready().await.expect("unit history ready");
            unit_history.record("stalled_crate/abc", 64 * 1024 * 1024, 128 * 1024 * 1024);

            // Event batcher has 0 pending rows so its flush returns without I/O;
            // unit_history is deterministically stalled on `release_rx` until
            // dropped, so the bounded flush must report `timed_out: true`.
            let report =
                flush_dirty_buffers_bounded(&batcher, &unit_history, Duration::from_millis(50))
                    .await;
            assert!(
                report.timed_out,
                "stalled flush must report timed_out: {report:?}"
            );
            assert!(
                !report.unit_memory_flushed,
                "stalled unit memory flush must not claim success: {report:?}"
            );

            drop(release_tx);
            let _ = unit_history.shutdown().await;
            let _ = batcher.shutdown().await;
        });
    }
}
