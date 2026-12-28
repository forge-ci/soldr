use super::*;
use soldr_core::core::CommandEnvExt as _;
use std::sync::mpsc::channel;
use std::time::Duration;

/// The write stalls for longer than the lock watchdog's limit, as a loaded
/// disk does. The watchdog reads its limit once per process and aborts it, so
/// the scenario runs in a child test process with a 1 s limit (soldr#5255).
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

fn line(index: usize) -> Vec<u8> {
    format!("{index}\n").into_bytes()
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 2
)]
#[ignore = "child process of a_write_slower_than_the_hold_limit_does_not_abort_the_daemon"]
async fn slow_write_child() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = temp.path().join("lines.jsonl");
    let (entered_tx, entered) = channel();
    let (release, released) = channel::<()>();
    let mut write = reopening_sink();
    let appender = LineAppender::start(
        "slow-writer",
        Box::new(move |path, bytes| {
            let _ = entered_tx.send(());
            // Returns at once for every write after `release` is dropped.
            let _ = crate::platform::wait::recv_for(&released, Duration::from_secs(600));
            write(path, bytes)
        }),
    )
    .expect("writer thread");
    assert!(appender.append(&path, line(0)));
    crate::platform::wait::recv_for(&entered, Duration::from_secs(60))
        .expect("the writer reaches the file");

    // Past the 1 s limit across at least one full 1 s watchdog tick, with the
    // write still stalled.
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(2_200)).await;

    // A full queue drops and counts instead of blocking.
    let accepted = (1..=QUEUE_CAPACITY + 10)
        .filter(|index| appender.append(&path, line(*index)))
        .count();
    assert_eq!(accepted, QUEUE_CAPACITY);
    assert_eq!(appender.dropped(), 10);
    let late = appender.append_and_wait(&path, line(0), Duration::from_millis(30));
    assert!(!late.await, "a full queue cannot take a line");

    // Shutdown's flush waits for the stalled write, then keeps every line.
    let mut flush = std::pin::pin!(appender.flush());
    assert!(
        kernal_api::rt::tokio::time::timeout(Duration::from_millis(50), &mut flush)
            .await
            .is_err(),
        "flush returned before the write finished"
    );
    drop(release);
    flush.await;

    let written = std::fs::read_to_string(&path).expect("lines");
    let expected: String = (0..=QUEUE_CAPACITY).map(|i| format!("{i}\n")).collect();
    assert_eq!(written, expected);
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 4
)]
async fn concurrent_appends_stay_whole_and_keep_each_producer_order() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = temp.path().join("lines.jsonl");
    let appender = std::sync::Arc::new(
        LineAppender::start("order-writer", reopening_sink()).expect("writer thread"),
    );
    let producers: Vec<_> = (0..8)
        .map(|producer| {
            let (appender, path) = (std::sync::Arc::clone(&appender), path.clone());
            kernal_api::rt::tokio::spawn(async move {
                for index in 0..50 {
                    let bytes = format!("{producer} {index}\n").into_bytes();
                    let limit = Duration::from_secs(60);
                    assert!(appender.append_and_wait(&path, bytes, limit).await);
                }
            })
        })
        .collect();
    for producer in producers {
        producer.await.expect("producer");
    }

    let written = std::fs::read_to_string(&path).expect("lines");
    assert_eq!(written.lines().count(), 400);
    for producer in 0..8 {
        let prefix = format!("{producer} ");
        let seen: Vec<_> = written
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .collect();
        let expected: Vec<_> = (0..50).map(|i| i.to_string()).collect();
        assert_eq!(seen, expected);
    }
}
