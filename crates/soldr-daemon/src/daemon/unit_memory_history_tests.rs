//! RED -> GREEN coverage for the soldr#3152 per-unit memory history backed by
//! the daemon-private `zackees/fjall` KV store (`unit-memory-kv/`).

use super::*;
use soldr_core::core::CommandEnvExt as _;

const MIB: u64 = 1024 * 1024;

#[test]
fn a_recorded_unit_round_trips() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open kv");
    kv.record("zccache/0123456789abcdef", 90 * MIB, 1_356 * MIB, 1_000)
        .expect("record");
    let unit = kv
        .lookup("zccache/0123456789abcdef")
        .expect("lookup")
        .expect("unit present");
    assert_eq!(unit.peak_rss_bytes, 90 * MIB);
    assert_eq!(unit.tree_peak_rss_bytes, 1_356 * MIB);
    assert_eq!(unit.updated_ms, 1_000);
    assert_eq!(unit.samples, 1);
}

#[test]
fn the_latest_measurement_replaces_the_stored_peak_and_counts_samples() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open kv");
    kv.record("soldr_cli/aaaa", 100 * MIB, 5_000 * MIB, 1_000)
        .expect("first");
    kv.record("soldr_cli/aaaa", 80 * MIB, 1_400 * MIB, 2_000)
        .expect("second");
    let unit = kv
        .lookup("soldr_cli/aaaa")
        .expect("lookup")
        .expect("present");
    assert_eq!(unit.peak_rss_bytes, 80 * MIB);
    assert_eq!(unit.tree_peak_rss_bytes, 1_400 * MIB);
    assert_eq!(unit.updated_ms, 2_000);
    assert_eq!(unit.samples, 2);
}

#[test]
fn an_unseen_unit_has_no_history() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open kv");
    assert!(kv.lookup("never/seen").expect("lookup").is_none());
}

#[test]
fn rows_are_tagged_prost_and_untagged_bytes_are_refused() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open kv");
    kv.record("anyhow/bbbb", 10 * MIB, 12 * MIB, 5)
        .expect("record");
    let raw = kv
        .raw_get("anyhow/bbbb")
        .expect("raw_get")
        .expect("raw row");
    assert_eq!(raw.first(), Some(&crate::core::wire::REDB_TAG_PROST));

    kv.raw_put("untagged/cccc", &[0x08u8, 0x01])
        .expect("insert untagged");
    assert!(
        kv.lookup("untagged/cccc").is_err(),
        "an untagged row must be refused"
    );
}

#[test]
fn load_all_reads_every_recorded_unit() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open kv");
    kv.record("a/1", 1, 2, 10).expect("a");
    kv.record("b/2", 3, 4, 20).expect("b");
    let mut all = kv.load_all().expect("load all");
    all.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].0, "a/1");
    assert_eq!(all[0].1.tree_peak_rss_bytes, 2);
    assert_eq!(all[1].0, "b/2");
    assert_eq!(all[1].1.peak_rss_bytes, 3);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn the_recorder_answers_lookups_immediately_and_persists_on_flush() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");

    let history = UnitMemoryHistory::start(kv_dir.clone());
    history.record("zccache/abcd", 90 * MIB, 1_356 * MIB);
    let unit = history
        .lookup("zccache/abcd")
        .expect("recorded unit visible at once");
    assert_eq!(unit.tree_peak_rss_bytes, 1_356 * MIB);
    history.shutdown().await.expect("flush and shutdown");

    // A fresh daemon generation warms its map from the Fjall store.
    let restarted = UnitMemoryHistory::start(kv_dir);
    restarted.ready().await.expect("warm load");
    let unit = restarted
        .lookup("zccache/abcd")
        .expect("persisted across restart");
    assert_eq!(unit.peak_rss_bytes, 90 * MIB);
    assert_eq!(unit.tree_peak_rss_bytes, 1_356 * MIB);
    assert_eq!(unit.samples, 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn an_all_zero_measurement_is_not_recorded() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let history = UnitMemoryHistory::start(temp.path().join("unit-memory-kv"));
    history.record("hit/eeee", 0, 0);
    history.flush().await.expect("flush");
    assert!(history.lookup("hit/eeee").is_none());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_spawn_instant_reading_is_not_remembered() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let history = UnitMemoryHistory::start(temp.path().join("unit-memory-kv"));
    history.record("tempfile/a1ec", 40 * 1024, 40 * 1024);
    history.flush().await.expect("flush");
    assert!(history.lookup("tempfile/a1ec").is_none());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_spawn_instant_reading_never_overwrites_a_real_peak() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let history = UnitMemoryHistory::start(temp.path().join("unit-memory-kv"));
    history.record("running_process/1643", 487 * MIB, 500 * MIB);
    history.record("running_process/1643", 40 * 1024, 40 * 1024);
    history.flush().await.expect("flush");
    let unit = history
        .lookup("running_process/1643")
        .expect("real peak kept");
    assert_eq!(unit.tree_peak_rss_bytes, 500 * MIB);
    assert_eq!(unit.samples, 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_garbage_row_does_not_discard_the_valid_history() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");
    {
        let kv = UnitMemoryKv::open(&kv_dir).expect("open");
        kv.record("good/0001", 100 * MIB, 2_000 * MIB, 1_000)
            .expect("record");
        kv.raw_put("bad/0002", &[0xFFu8, 0x00, 0x13])
            .expect("garbage");
    }
    let history = UnitMemoryHistory::start(kv_dir);
    history.ready().await.unwrap();
    let unit = history.lookup("good/0001").expect("valid row survives");
    assert_eq!(unit.peak_rss_bytes, 100 * MIB);
    assert!(history.lookup("bad/0002").is_none());
}

#[test]
fn load_all_skips_an_undecodable_row() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open");
    kv.record("good/0001", 1, 2, 10).expect("good");
    kv.raw_put("bad/0002", &[0xFFu8, 0x00, 0x13])
        .expect("garbage");
    let all = kv.load_all().expect("load all");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].0, "good/0001");
}

#[test]
fn record_overwrites_an_undecodable_row() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open");
    kv.raw_put("bad/0002", &[0xFFu8, 0x00, 0x13])
        .expect("garbage");
    kv.record("bad/0002", 10 * MIB, 20 * MIB, 5)
        .expect("record over garbage");
    let unit = kv.lookup("bad/0002").expect("lookup").expect("present");
    assert_eq!(unit.samples, 1);
    assert_eq!(unit.peak_rss_bytes, 10 * MIB);
}

fn seed_trusted_row(kv_dir: &std::path::Path, key: &str, samples: u64) {
    let kv = UnitMemoryKv::open(kv_dir).expect("open");
    for i in 0..samples {
        kv.record(key, 900 * MIB, 4_000 * MIB, i64::try_from(i).unwrap())
            .expect("seed");
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_record_during_the_warm_load_keeps_the_stored_sample_count() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");
    seed_trusted_row(&kv_dir, "heavy/abcd", 5);

    let history = UnitMemoryHistory::start(kv_dir);
    history.record("heavy/abcd", 100 * MIB, 200 * MIB);
    history.ready().await.expect("warm load");
    let unit = history.lookup("heavy/abcd").expect("unit");
    assert!(unit.samples >= 6, "samples reset to {}", unit.samples);
    assert_eq!(unit.tree_peak_rss_bytes, 4_000 * MIB);
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 2
)]
async fn admission_lookup_waits_for_the_warm_load() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");
    seed_trusted_row(&kv_dir, "heavy/abcd", 5);

    let history = UnitMemoryHistory::start(kv_dir);
    let unit = history
        .lookup_after_load("heavy/abcd", std::time::Duration::from_secs(30))
        .expect("trusted history visible to admission after restart");
    assert_eq!(unit.samples, 5);
}

#[test]
fn prune_to_cap_bounds_stored_units_and_startup_load_is_bounded() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv = UnitMemoryKv::open(&temp.path().join("unit-memory-kv")).expect("open");
    let total = 2_000_i64;
    let batch: Vec<(String, u64, u64, i64)> = (1..=total)
        .map(|i| (format!("crate_{i}/hash_{i:06}"), 20 * MIB, 40 * MIB, i * 10))
        .collect();
    kv.record_batch(&batch).expect("seed batch");

    let bounded = kv.load_recent(256).expect("bounded startup load");
    assert_eq!(bounded.len(), 256);
    assert_eq!(
        bounded.first().expect("newest").1.updated_ms,
        total * 10,
        "startup load must start from the newest updated_ms"
    );

    let removed = kv.prune_to_cap(1_000).expect("prune to cap");
    assert_eq!(removed, 1_000);
    assert_eq!(kv.count().expect("count"), 1_000);
    let remaining = kv.load_all().expect("load all");
    let min_updated = remaining
        .iter()
        .map(|(_, u)| u.updated_ms)
        .min()
        .expect("min updated");
    assert_eq!(min_updated, 1_001 * 10, "must retain newest 1,000 rows");
}

#[test]
fn corrupt_fjall_dir_recovers_cleanly_without_panicking() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");
    {
        let kv = UnitMemoryKv::open(&kv_dir).expect("initial open");
        kv.record("ok/1", 20 * MIB, 30 * MIB, 100).expect("seed");
    }
    // Inject a non-numeric keyspace directory (#4770 shape).
    std::fs::create_dir_all(kv_dir.join("keyspaces").join("not_a_number"))
        .expect("corrupt keyspace");
    assert!(
        UnitMemoryKv::open(&kv_dir).is_err(),
        "strict open must reject corrupt keyspace entry"
    );

    let recovered = UnitMemoryKv::open_or_recover(&kv_dir).expect("recover cleanly");
    recovered
        .record("fresh/1", 25 * MIB, 50 * MIB, 200)
        .expect("write after recovery");
    assert!(recovered.lookup("fresh/1").expect("lookup").is_some());
}

/// The write stalls for longer than the lock watchdog's limit, as a loaded
/// disk does. The watchdog reads its limit once per process and aborts it, so
/// the scenario runs in a child test process with a 1 s limit (soldr#5252).
#[test]
fn a_write_slower_than_the_hold_limit_does_not_abort_the_daemon() {
    let module = module_path!().split_once("::").expect("crate prefix").1;
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args([
            "--exact",
            &format!("{module}::slow_write_child"),
            "--ignored",
            "--nocapture",
        ])
        .env_key(soldr_core::core::EnvKey::SoldrLockHoldLimitSecs, "1");
    // nextest's slow-timeout bounds a hang first; this is only a backstop.
    let output = crate::platform::wait::output_for(&mut command, Duration::from_secs(600))
        .expect("run child test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child failed ({:?}):\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 2
)]
#[ignore = "child process of a_write_slower_than_the_hold_limit_does_not_abort_the_daemon"]
async fn slow_write_child() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = temp.path().join("unit-memory-kv");
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let history = UnitMemoryHistory::start_with_write_hook(
        kv_dir.clone(),
        Box::new(move || {
            let _ = entered_tx.send(());
            // Returns at once for every write after `release` is dropped.
            let _ = released.recv();
        }),
    );
    history.record("slow/0001", 100 * MIB, 200 * MIB);
    entered.recv().await.expect("the writer reaches the store");

    // Past the 1 s limit across at least one full 1 s watchdog tick, with the
    // write still stalled.
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(2_200)).await;

    // Readers and recorders do not wait for the write.
    history.record("slow/0002", 300 * MIB, 400 * MIB);
    assert!(history.lookup("slow/0001").is_some());
    assert!(history
        .lookup_after_load("slow/0002", Duration::from_secs(30))
        .is_some());

    // A flush and a shutdown both wait for it. Polling the flush here queues
    // it before the shutdown: a flush queued after a shutdown is dropped.
    let mut flush = std::pin::pin!(history.flush());
    assert!(
        kernal_api::rt::tokio::time::timeout(Duration::from_millis(50), &mut flush)
            .await
            .is_err(),
        "flush returned before the write finished"
    );
    let closer = history.clone();
    let shutdown = kernal_api::rt::tokio::spawn(async move { closer.shutdown().await });

    drop(release);
    flush.await.expect("flush");
    shutdown.await.expect("shutdown task").expect("shutdown");

    // Shutdown drained the queue and released the store.
    let kv = UnitMemoryKv::open(&kv_dir).expect("store closed by shutdown");
    assert!(kv.lookup("slow/0001").expect("lookup").is_some());
    assert!(kv.lookup("slow/0002").expect("lookup").is_some());
}
