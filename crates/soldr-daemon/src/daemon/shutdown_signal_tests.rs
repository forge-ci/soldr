//! soldr#3158: the guarantees the broker's shutdown depends on.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::ShutdownSignal;

const WAKE_BUDGET: Duration = Duration::from_secs(5);

/// The soldr#3158 regression, at the primitive level: N loops park on one
/// signal, one `request()` must wake **all** of them. `Notify::notify_one()`
/// wakes exactly one and leaves the rest parked forever, which is how a
/// cooperative broker stop came to burn its full drain deadline on every run.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn request_wakes_every_waiter_not_just_one() {
    const WAITERS: usize = 4;

    let signal = Arc::new(ShutdownSignal::default());
    let woken = Arc::new(AtomicUsize::new(0));

    let waiters: Vec<_> = (0..WAITERS)
        .map(|_| {
            let signal = Arc::clone(&signal);
            let woken = Arc::clone(&woken);
            kernal_api::rt::tokio::spawn(async move {
                signal.wait().await;
                woken.fetch_add(1, Ordering::Release);
            })
        })
        .collect();

    // Let every waiter register before the request lands.
    kernal_api::rt::tokio::task::yield_now().await;
    signal.request();

    for waiter in waiters {
        kernal_api::rt::tokio::time::timeout(WAKE_BUDGET, waiter)
            .await
            .expect("every waiter must wake from one request")
            .expect("waiter task must not panic");
    }
    assert_eq!(woken.load(Ordering::Acquire), WAITERS);
}

/// A request that lands before anyone waits must not be lost: `wait()` reads
/// the latched flag rather than parking on a notification that already fired.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn request_before_any_waiter_is_latched() {
    let signal = ShutdownSignal::default();
    assert!(!signal.is_requested());
    signal.request();
    assert!(signal.is_requested());

    kernal_api::rt::tokio::time::timeout(WAKE_BUDGET, signal.wait())
        .await
        .expect("a latched request must resolve wait() immediately");
}

/// `wait()` is used inside `kernal_api::rt::tokio::select!`, so it is dropped every time a
/// sibling branch wins. A drop must not consume the request.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn wait_is_cancel_safe_inside_select() {
    let signal = Arc::new(ShutdownSignal::default());

    // Drop a `wait()` future that raced the request: `notify_waiters()` may
    // have already marked it notified, and a notification consumed by a
    // dropped future is gone. The latched flag is what makes the next pass
    // observe the request anyway.
    let racing = Arc::clone(&signal);
    let select_pass = kernal_api::rt::tokio::spawn(async move {
        kernal_api::rt::tokio::select! {
            () = racing.wait() => "shutdown",
            () = kernal_api::rt::tokio::time::sleep(Duration::from_millis(1)) => "sibling",
        }
    });
    signal.request();
    let _ = kernal_api::rt::tokio::time::timeout(WAKE_BUDGET, select_pass)
        .await
        .expect("select pass must finish");

    // The next pass — the loop's next iteration — must still see it.
    kernal_api::rt::tokio::time::timeout(WAKE_BUDGET, signal.wait())
        .await
        .expect("a dropped wait() must not consume the shutdown request");
}

/// `request()` is called from a connection handler that cannot know whether
/// another handler already asked; repeating it must stay harmless.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn request_is_idempotent() {
    let signal = ShutdownSignal::default();
    signal.request();
    signal.request();
    signal.request();
    kernal_api::rt::tokio::time::timeout(WAKE_BUDGET, signal.wait())
        .await
        .expect("repeated requests must leave the signal resolved");
}

/// soldr#5310: a waiting daemon that gives up must not make the work it
/// interrupted look complete, or resume it.
#[test]
fn stop_when_latches_after_the_waiter_gives_up() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = crate::core::SoldrPaths::with_root(temp.path().join("root"));
    let signal = ShutdownSignal::default();
    let watched = paths.clone();
    signal
        .stop_when(move || crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&watched));
    let waiting =
        crate::daemon::lifecycle::root_offline::announce_waiting(&paths).expect("announce");
    assert!(signal.is_requested());
    drop(waiting);
    assert!(signal.is_requested(), "forgot that it was asked to stop");
}
