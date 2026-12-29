use super::*;
use std::sync::mpsc::{channel, sync_channel};
use std::sync::Arc;

#[test]
fn recv_for_times_out_and_reports_disconnect() {
    let (tx, rx) = channel::<u8>();
    assert!(matches!(
        recv_for(&rx, Duration::from_millis(20)),
        Err(WaitError::TimedOut(_))
    ));
    tx.send(7).expect("send");
    assert_eq!(recv_for(&rx, Duration::from_millis(20)).expect("value"), 7);
    drop(tx);
    assert!(matches!(
        recv_for(&rx, Duration::from_millis(20)),
        Err(WaitError::Disconnected)
    ));
}

#[test]
fn send_for_gives_the_value_back_when_full() {
    let (tx, rx) = sync_channel::<u8>(1);
    send_for(&tx, 1, Duration::from_millis(20)).expect("room");
    let (back, error) = send_for(&tx, 2, Duration::from_millis(20)).expect_err("full");
    assert_eq!(back, 2);
    assert!(matches!(error, WaitError::TimedOut(_)));
    drop(rx);
}

#[test]
fn join_for_returns_the_handle_on_timeout() {
    let (release_tx, release_rx) = channel::<()>();
    let handle = std::thread::spawn(move || {
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
        5
    });
    let (handle, error) = join_for(handle, Duration::from_millis(20)).expect_err("still running");
    assert!(matches!(error, WaitError::TimedOut(_)));
    release_tx.send(()).expect("release");
    let value = join_for(handle.expect("handle back"), Duration::from_secs(10)).expect("joined");
    assert_eq!(value, 5);
}

#[test]
fn barrier_releases_a_full_generation_and_times_out_a_short_one() {
    let barrier = Arc::new(Barrier::new(2));
    let peer = Arc::clone(&barrier);
    let other = std::thread::spawn(move || peer.wait_for(Duration::from_secs(10)).is_ok());
    assert!(barrier.wait_for(Duration::from_secs(10)).is_ok());
    assert!(join_for(other, Duration::from_secs(10)).expect("joined"));
    assert!(matches!(
        barrier.wait_for(Duration::from_millis(20)),
        Err(WaitError::TimedOut(_))
    ));
}

#[test]
fn file_lock_times_out_while_another_handle_holds_it() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = dir.path().join("lock");
    let holder = File::create(&path).expect("create");
    lock_exclusive_for(&holder, Duration::from_secs(5)).expect("free");
    let contender = File::open(&path).expect("open");
    let error = lock_exclusive_for(&contender, Duration::from_millis(30)).expect_err("held");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    drop(holder);
    lock_shared_for(&contender, Duration::from_secs(5)).expect("released");
}

#[test]
fn wait_recv_for_registers_and_unregisters_in_lock_watchdog() {
    let (tx, rx) = sync_channel::<u8>(1);
    let (entered_tx, entered_rx) = channel::<()>();
    let waiter = std::thread::spawn(move || {
        let _ = entered_tx.send(());
        // Long wait budget woken immediately by `tx.try_send(1)` once the main
        // thread observes the watchdog registration (soldr#5668).
        let _ = recv_for(&rx, Duration::from_secs(10));
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("entered");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut observed = false;
    while Instant::now() < deadline {
        if super::super::sync::has_registered_wait(super::super::sync::SyncEntryKind::WaitRecvFor) {
            observed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = tx.try_send(1);
    join_for(waiter, Duration::from_secs(10)).expect("joined waiter");
    assert!(
        observed,
        "wait::recv_for must register in soldr-lock-watchdog while blocked (soldr#4769)"
    );
    assert!(
        !super::super::sync::has_registered_wait(super::super::sync::SyncEntryKind::WaitRecvFor),
        "wait::recv_for must unregister once complete"
    );
}

#[test]
fn constrained_bounded_channel_backpressure_and_join_complete_deterministically() {
    let (tx, rx) = sync_channel::<usize>(2);
    let consumer = std::thread::spawn(move || {
        let mut sum = 0usize;
        while let Ok(v) = recv_for(&rx, Duration::from_secs(5)) {
            sum += v;
        }
        sum
    });
    for i in 1..=64 {
        send_for(&tx, i, Duration::from_secs(5)).expect("send under backpressure");
    }
    drop(tx);
    let total = join_for(consumer, Duration::from_secs(5)).expect("consumer joined");
    assert_eq!(total, (1..=64).sum::<usize>());
}
