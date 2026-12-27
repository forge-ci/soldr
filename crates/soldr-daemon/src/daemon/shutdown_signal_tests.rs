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

/// soldr#5570: an async task already parked in `signal.wait()` must wake
/// promptly when a daemon posts its waiting sentinel for a `stop_when` signal.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn stop_when_wakes_parked_waiter_when_daemon_announces_waiting() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = crate::core::SoldrPaths::with_root(temp.path().join("root"));
    let signal = Arc::new(ShutdownSignal::default());
    let watched = paths.clone();
    signal
        .stop_when(move || crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&watched));

    let waiter_signal = Arc::clone(&signal);
    let waiter = kernal_api::rt::tokio::spawn(async move {
        waiter_signal.wait().await;
    });

    // Let the waiter register and park on `notified.await` before announcing.
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!waiter.is_finished(), "waiter must still be parked");

    let waiting =
        crate::daemon::lifecycle::root_offline::announce_waiting(&paths).expect("announce");
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("parked wait() must wake promptly once daemon_is_waiting becomes true")
        .expect("waiter task must not panic");

    drop(waiting);
    assert!(
        signal.is_requested(),
        "waking from stop_when must keep shutdown latched"
    );
}

/// soldr#5570: installing `stop_when` after a waiter is already parked must
/// still wake the waiter once the predicate holds.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn stop_when_installed_after_wait_started_wakes_waiter() {
    use std::sync::atomic::AtomicBool;

    let signal = Arc::new(ShutdownSignal::default());
    let flag = Arc::new(AtomicBool::new(false));

    let waiter_signal = Arc::clone(&signal);
    let waiter = kernal_api::rt::tokio::spawn(async move {
        waiter_signal.wait().await;
    });

    kernal_api::rt::tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!waiter.is_finished(), "waiter must still be parked");

    let predicate_flag = Arc::clone(&flag);
    signal.stop_when(move || predicate_flag.load(Ordering::Acquire));
    kernal_api::rt::tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !waiter.is_finished(),
        "waiter must stay parked while predicate is still false"
    );

    flag.store(true, Ordering::Release);
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("waiter parked before stop_when must wake once predicate flips")
        .expect("waiter task must not panic");
}

/// soldr#5570: when `is_requested()` observes `stop_when == true`, it must
/// wake all parked `wait()` callers via `notify_waiters()`.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn is_requested_observing_stop_when_wakes_all_parked_waiters() {
    use std::sync::atomic::AtomicBool;

    const WAITERS: usize = 4;
    let signal = Arc::new(ShutdownSignal::default());
    let flag = Arc::new(AtomicBool::new(false));
    let predicate_flag = Arc::clone(&flag);
    signal.stop_when(move || predicate_flag.load(Ordering::Acquire));

    let waiters: Vec<_> = (0..WAITERS)
        .map(|_| {
            let waiter_signal = Arc::clone(&signal);
            kernal_api::rt::tokio::spawn(async move {
                waiter_signal.wait().await;
            })
        })
        .collect();

    kernal_api::rt::tokio::time::sleep(Duration::from_millis(25)).await;
    flag.store(true, Ordering::Release);
    assert!(signal.is_requested());

    for waiter in waiters {
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("every parked waiter must wake once is_requested latches stop_when")
            .expect("waiter task must not panic");
    }
}
