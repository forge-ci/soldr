use super::*;
use crate::daemon::accept_retry::tests::in_own_process;
use crate::platform::process::open_files::set_open_file_soft_limit;
use kernal_api::ipc::raw::local_socket::tokio::{prelude::*, Listener, Stream};

fn socket(descriptor: i32, inode: u64) -> Suspect {
    Suspect::HungUp(HungUpSocket { descriptor, inode })
}

#[test]
fn a_socket_is_leaked_only_when_three_sweeps_in_a_row_see_it() {
    let mut check = LeakCheck::default();
    assert_eq!(check.sweep(vec![socket(5, 1)], Some(1000)), Verdict::Clean);
    // Same number, different socket: the first one was closed.
    assert_eq!(check.sweep(vec![socket(5, 2)], Some(1000)), Verdict::Clean);
    assert_eq!(check.sweep(vec![socket(5, 2)], Some(1000)), Verdict::Clean);
    assert_eq!(
        check.sweep(vec![socket(5, 2)], Some(1000)),
        Verdict::Leaking(1)
    );
    // It is reported again for as long as it lasts.
    assert_eq!(
        check.sweep(vec![socket(5, 2)], Some(1000)),
        Verdict::Leaking(1)
    );
    assert_eq!(check.sweep(Vec::new(), Some(1000)), Verdict::Clean);
}

#[test]
fn leaks_holding_a_quarter_of_the_limit_are_fatal() {
    let sockets = |count| (0..count).map(|n| socket(n, 7)).collect::<Vec<_>>();
    let mut check = LeakCheck::default();
    check.sweep(sockets(25), Some(100));
    check.sweep(sockets(25), Some(100));
    assert_eq!(check.sweep(sockets(24), Some(100)), Verdict::Leaking(24));
    check.sweep(sockets(25), Some(100));
    check.sweep(sockets(25), Some(100));
    assert_eq!(check.sweep(sockets(25), Some(100)), Verdict::Fatal(25));
    // A host without a limit cannot run out.
    assert_eq!(check.sweep(sockets(25), None), Verdict::Leaking(25));
}

#[test]
fn a_session_is_a_suspect_only_while_it_waits_for_a_request() {
    let waiting = |id| {
        suspects()
            .expect("suspects")
            .0
            .contains(&Suspect::IdleSession(id))
    };
    let session = IdleSession::begin();
    let id = session.0;
    assert!(waiting(id));
    let wire = Suspect::IdleSession(id).to_wire();
    assert!(report().suspects.contains(&wire));
    drop(session);
    assert!(!waiting(id));
}

/// Accept connections whose client has already gone, and keep them.
async fn leak(listener: &Listener, path: &std::path::Path, count: usize) -> Vec<Stream> {
    let mut kept = Vec::new();
    for _ in 0..count {
        let budget = Duration::from_secs(2);
        let client =
            crate::platform::ipc::connect::connect_unix(path, budget, budget).expect("connect");
        kept.push(listener.accept().await.expect("accept"));
        drop(client);
    }
    kept
}

/// Leak real sockets in a child process: it reports them, then exits.
#[test]
fn leaked_sockets_are_logged_repeatedly_then_exit_the_process() {
    if hung_up_sockets().is_err() {
        eprintln!("skipping: this host cannot report hung-up sockets");
        return;
    }
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    if let Some(child) = in_own_process(
        "daemon::handle_leak::tests::leaked_sockets_are_logged_repeatedly_then_exit_the_process",
        temp.path(),
    ) {
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert_eq!(child.exit_code, HANDLE_LEAK_EXIT_CODE, "{stderr}");
        let repeats = stderr
            .matches("HANDLE LEAK DETECTED!!! 4 handles (4 sockets")
            .count();
        assert!(repeats >= 2, "reported {repeats} times: {stderr}");
        assert!(
            stderr.contains("HANDLE LEAK DETECTED!!! Exiting: "),
            "{stderr}"
        );
        return;
    }
    set_open_file_soft_limit(200).expect("lower the soft limit");
    let sockets = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = sockets.path().join("leak.sock");
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let listener =
            crate::daemon::session_endpoint::bind_session_listener(&path.display().to_string())
                .expect("bind");
        let sweep_for = |limit| {
            kernal_api::rt::tokio::time::timeout(
                limit,
                sweep_every("test", Duration::from_millis(100), None),
            )
        };
        let _few = leak(&listener, &path, 4).await;
        let _ = sweep_for(Duration::from_secs(1)).await;
        let _many = leak(&listener, &path, 60).await;
        let _ = sweep_for(Duration::from_secs(5)).await;
    });
    panic!("the process outlived its leak");
}
