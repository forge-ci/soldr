use super::*;
use crate::daemon::accept_retry::tests::in_own_process;
use crate::platform::process::open_files::set_open_file_soft_limit;
use kernal_api::ipc::raw::local_socket::tokio::{prelude::*, Listener, Stream};

#[test]
fn leaks_holding_a_quarter_of_the_limit_are_fatal() {
    assert!(!is_fatal(24, Some(100)));
    assert!(is_fatal(25, Some(100)));
    assert!(!is_fatal(0, Some(100)));
    assert!(!is_fatal(0, Some(0)));
    // A host without a limit cannot run out.
    assert!(!is_fatal(1_000_000, None));
}

#[test]
fn a_session_is_a_suspect_only_while_it_waits_for_a_request() {
    let session = IdleSession::begin();
    let suspect = WireHandleSuspect {
        kind: WireSuspectKind::IdleSession.into(),
        slot: 0,
        object: session.0,
    };
    assert!(report().suspects.contains(&suspect));
    drop(session);
    assert!(!report().suspects.contains(&suspect));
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
    if !report().sees_closed_peers {
        eprintln!("skipping: this host cannot report sockets whose peer closed");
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
            .matches("HANDLE LEAK DETECTED!!! 4 sockets whose peer closed")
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
                watch(
                    "test",
                    Timing::quick(Duration::from_millis(100)),
                    None,
                    || 0,
                ),
            )
        };
        let _few = leak(&listener, &path, 4).await;
        let _ = sweep_for(Duration::from_secs(1)).await;
        let _many = leak(&listener, &path, 60).await;
        let _ = sweep_for(Duration::from_secs(5)).await;
    });
    panic!("the process outlived its leak");
}
