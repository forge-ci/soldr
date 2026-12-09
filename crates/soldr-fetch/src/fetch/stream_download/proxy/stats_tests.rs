use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use super::*;

fn store_dir() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join("tmp")).unwrap();
    dir
}

#[test]
fn persist_does_not_hold_mutex_across_write() {
    let stats = Arc::new(ProxyStats::default());
    stats.hits.store(3, Ordering::Relaxed);
    stats.account(
        "crates",
        RouteBytes {
            hits: 3,
            served: 1024,
            saved: 1024,
            ..RouteBytes::default()
        },
    );

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let stats_writer = Arc::clone(&stats);
    let writer = std::thread::spawn(move || {
        let mut captured = Vec::new();
        stats_writer.persist_with(|bytes| {
            captured.extend_from_slice(bytes);
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        captured
    });

    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // No ProxyStats Mutex may be held while the blocking disk write runs.
    {
        let active = stats
            .persist_writing
            .try_lock()
            .expect("persist_writing mutex must not be held during write");
        assert!(*active, "persist slot should be marked active");
    }
    assert!(
        stats.routes.try_lock().is_some(),
        "routes mutex must not be held during write"
    );
    assert!(
        stats.jobs.try_lock().is_some(),
        "jobs mutex must not be held during write"
    );
    // Concurrent accounting must proceed unobstructed while disk I/O is blocked.
    stats.account(
        "crates",
        RouteBytes {
            hits: 1,
            served: 512,
            saved: 512,
            ..RouteBytes::default()
        },
    );

    release_tx.send(()).unwrap();
    let written = writer.join().unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(snapshot["hits"], 3);
    assert_eq!(snapshot["routes"]["crates"]["bytes_served"], 1024);

    assert!(
        !*stats.persist_writing.lock(),
        "persist slot must be released after write completes"
    );
}

#[test]
fn concurrent_persist_serializes_and_writes_valid_atomic_json() {
    let store = store_dir();
    let stats = Arc::new(ProxyStats::default());
    let done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));

    let reader_path = store.path().join("stats.json");
    let reader_done = Arc::clone(&done);
    let reader_count = Arc::clone(&reads);
    let reader = std::thread::spawn(move || {
        while !reader_done.load(Ordering::Relaxed) {
            if let Ok(bytes) = fs::read(&reader_path) {
                let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                    .expect("stats.json must always contain valid JSON");
                assert!(parsed["hits"].is_u64());
                reader_count.fetch_add(1, Ordering::Relaxed);
            }
            std::thread::yield_now();
        }
    });

    let threads = 6usize;
    let iters = 15usize;
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let stats = Arc::clone(&stats);
        let dir = store.path().to_path_buf();
        handles.push(std::thread::spawn(move || {
            for _ in 0..iters {
                stats.hits.fetch_add(1, Ordering::Relaxed);
                stats.account(
                    "pypi",
                    RouteBytes {
                        hits: 1,
                        served: 100,
                        saved: 100,
                        ..RouteBytes::default()
                    },
                );
                stats.persist(&dir).unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();

    let final_bytes = fs::read(store.path().join("stats.json")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&final_bytes).unwrap();
    let expected = (threads * iters) as u64;
    assert_eq!(snapshot["hits"], expected);
    assert_eq!(snapshot["routes"]["pypi"]["hits"], expected);
    assert_eq!(snapshot["routes"]["pypi"]["bytes_served"], expected * 100);
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 2
)]
async fn stats_persister_coalesces_bursts_without_blocking_caller() {
    let store = store_dir();
    let stats = Arc::new(ProxyStats::default());
    let writes = Arc::new(AtomicUsize::new(0));
    let (first_started_tx, first_started_rx) = mpsc::channel();
    let (release_first_tx, release_first_rx) = mpsc::channel();
    let release_first_rx = Arc::new(crate::platform::sync::Mutex::new(Some(release_first_rx)));
    let (second_done_tx, second_done_rx) = mpsc::channel();

    let dir = store.path().to_path_buf();
    let write_count = Arc::clone(&writes);
    let persister = StatsPersister::start_with_writer(Arc::clone(&stats), move |stats| {
        let n = write_count.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            let _ = first_started_tx.send(());
            let rx = release_first_rx.lock().take().unwrap();
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
        stats.persist(&dir).unwrap();
        if n == 2 {
            let _ = second_done_tx.send(());
        }
        Ok(())
    });

    stats.hits.store(1, Ordering::Relaxed);
    persister.schedule();

    kernal_api::rt::tokio::task::spawn_blocking(move || {
        first_started_rx.recv_timeout(Duration::from_secs(5))
    })
    .await
    .unwrap()
    .expect("first background write should start");

    // Burst 50 updates while the first write is blocked; schedule() must return
    // immediately and coalesce all 50 updates into a single follow-up write.
    for _ in 0..50 {
        stats.hits.fetch_add(1, Ordering::Relaxed);
        persister.schedule();
    }

    release_first_tx.send(()).unwrap();
    kernal_api::rt::tokio::task::spawn_blocking(move || {
        second_done_rx.recv_timeout(Duration::from_secs(5))
    })
    .await
    .unwrap()
    .expect("coalesced follow-up write should finish");

    assert_eq!(
        writes.load(Ordering::SeqCst),
        2,
        "burst during in-flight write must coalesce into one follow-up write"
    );
    let snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(store.path().join("stats.json")).unwrap()).unwrap();
    assert_eq!(snapshot["hits"], 51);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn stats_persister_writes_valid_json_to_disk() {
    let store = store_dir();
    let stats = Arc::new(ProxyStats::default());
    let persister = StatsPersister::start(store.path().to_path_buf(), Arc::clone(&stats));

    stats.hits.store(7, Ordering::Relaxed);
    stats.account(
        "rustup",
        RouteBytes {
            hits: 7,
            served: 700,
            saved: 700,
            ..RouteBytes::default()
        },
    );
    persister.schedule();

    let snapshot = kernal_api::rt::tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(bytes) = fs::read(store.path().join("stats.json")) {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if value["hits"] == 7 {
                        return value;
                    }
                }
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stats.json should be written by background persister");

    assert_eq!(snapshot["routes"]["rustup"]["bytes_saved"], 700);
}
