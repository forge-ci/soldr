//! End-to-end tests for the SESSION endpoint per-connection handler
//! (soldr#2388 Step 6d). Both Option-A properties are proven on the **same**
//! handler over an in-memory duplex:
//!
//! - `session_endpoint_serves_real_compile_via_mux`: a real rustc compile flows
//!   client → `serve_session_connection` (mux `Payload{0x5350}` → replay →
//!   `serve_session_compile`) → embedded zccache → `SessionFrame`s, exit 0 with
//!   `cache_outcome`/`compile_id` metadata. No spawned child at the session
//!   layer.
//! - `session_endpoint_answers_backend_handle_probe`: a `BackendHandle` liveness
//!   probe on the same handler is answered (mux `ProbeAnswered`), so the SESSION
//!   endpoint stays broker-probe-compatible — the coexistence Option A requires.

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use running_process::broker::backend_handle::DaemonProcess;
use running_process::broker::protocol::{
    encode_framed, try_decode_framed, Endpoint, Frame, BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL,
};
use running_process::broker::protocol_v2::{
    session_frame, SessionEnvVar, SessionExit, SessionFrame,
};
use running_process::broker::session_codec::{encode_session_frame, try_decode_session_frame};

use std::sync::Arc;

use super::{
    bind_session_listener, handoff_endpoint_path, private_control_endpoint_from_session,
    serve_handoff_endpoint_with_readiness, serve_session_connection,
    serve_session_endpoint_with_readiness, soldr_session_endpoint_mux, spawn_handoff_control_plane,
    spawn_session_control_plane, CompileServiceReadiness, SessionControlListener,
};
use crate::core::SoldrPaths;
use crate::zccache_embedded::SoldrZccacheService;

/// Nonce length for a `BackendHandle` endpoint probe request
/// (`endpoint_probe_request_from_frame` requires exactly 32 bytes).
const PROBE_NONCE_BYTES: usize = 32;

// The macOS bind-then-tighten permission test and the Unix
// missing-parent bind test live in
// `crates/soldr-platform/src/platform_{linux,macos}/ipc/listener.rs` — they
// exercise host-specific bind mechanics now owned by the platform listener leaf.

#[test]
fn private_endpoints_are_sibling_names_of_the_daemon_session_path() {
    let session = "/home/me/.soldr/routes/a/soldr-daemon.session.sock";
    assert_eq!(
        private_control_endpoint_from_session(session),
        "/home/me/.soldr/routes/a/soldr-daemon.control.sock"
    );
    assert_eq!(
        handoff_endpoint_path(session),
        "/home/me/.soldr/routes/a/soldr-daemon.handoff.sock"
    );
}

#[test]
fn typed_endpoint_views_distinguish_logical_and_dialable_on_unix_and_windows() {
    let unix_session = super::SessionEndpoint::from_wire(
        "/home/me/.soldr/routes/a/soldr-daemon.session.sock",
        false,
    );
    let unix_control = unix_session.control_endpoint();
    let unix_handoff = unix_session.handoff_endpoint();
    assert_eq!(
        unix_control.logical(),
        "/home/me/.soldr/routes/a/soldr-daemon.control.sock"
    );
    assert_eq!(unix_control.dialable(), unix_control.logical());
    assert_eq!(
        unix_handoff.logical(),
        "/home/me/.soldr/routes/a/soldr-daemon.handoff.sock"
    );
    assert_eq!(unix_handoff.dialable(), unix_handoff.logical());

    let win_session =
        super::SessionEndpoint::from_wire("c%3A%5Csoldr%5Csoldr-daemon.session.sock", true);
    let win_control = win_session.control_endpoint();
    let win_handoff = win_session.handoff_endpoint();
    assert_eq!(
        win_control.logical(),
        "c%3A%5Csoldr%5Csoldr-daemon.control.sock"
    );
    assert_eq!(
        win_control.dialable(),
        r"\\.\pipe\c%3A%5Csoldr%5Csoldr-daemon.control.sock"
    );
    assert_eq!(
        win_handoff.logical(),
        "c%3A%5Csoldr%5Csoldr-daemon.handoff.sock"
    );
    assert_eq!(
        win_handoff.dialable(),
        r"\\.\pipe\c%3A%5Csoldr%5Csoldr-daemon.handoff.sock"
    );

    // An already-prefixed Windows pipe path must not double-prefix.
    let prefixed = super::ControlEndpoint::from_wire(
        r"\\.\pipe\c%3A%5Csoldr%5Csoldr-daemon.control.sock",
        true,
    );
    assert_eq!(
        prefixed.logical(),
        "c%3A%5Csoldr%5Csoldr-daemon.control.sock"
    );
    assert_eq!(
        prefixed.dialable(),
        r"\\.\pipe\c%3A%5Csoldr%5Csoldr-daemon.control.sock"
    );
}

fn test_daemon_identity() -> DaemonProcess {
    let endpoint = Endpoint {
        namespace_id: "shared".into(),
        path: "rpb-session-endpoint-e2e".into(),
    };
    DaemonProcess::current_process(endpoint, Some(30)).expect("current-process identity")
}

/// Read `SessionFrame`s off `client` until the terminal `Exit`.
async fn read_until_exit<R>(client: &mut R) -> (Vec<u8>, SessionExit)
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut stdout = Vec::new();
    loop {
        while let Some(decoded) = try_decode_session_frame(&buf).expect("decode session frame") {
            let consumed = decoded.consumed;
            let kind = decoded.frame.kind.clone();
            buf.drain(..consumed);
            match kind {
                Some(session_frame::Kind::Stdout(b)) => stdout.extend_from_slice(&b),
                Some(session_frame::Kind::Stderr(_)) => {}
                Some(session_frame::Kind::Exit(exit)) => return (stdout, exit),
                _ => {}
            }
        }
        let n = client.read(&mut chunk).await.expect("read from handler");
        assert!(n > 0, "handler closed before sending Exit");
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[test]
fn session_endpoint_serves_real_compile_via_mux() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            // Real rustc + the repo's pinned toolchain (mirrors the 6c
            // bridge test), but driven through the endpoint's mux handler.
            let current_dir = std::env::current_dir().expect("cwd");
            let repo = current_dir
                .ancestors()
                .find(|c| c.join("rust-toolchain.toml").is_file())
                .expect("find repo rust-toolchain.toml");
            let pinned = crate::core::read_rust_toolchain_manifest(repo)
                .expect("read rust-toolchain.toml")
                .channel
                .expect("rust-toolchain.toml declares a channel");
            let rustc = crate::test_support::rustc_from_env_or_path();

            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let project = temp.path().join("workspace");
            std::fs::create_dir_all(project.join("src")).expect("create src dir");
            std::fs::write(
                project.join("src/lib.rs"),
                "pub fn endpoint_answer() -> u32 { 6060 }\n",
            )
            .expect("write source");

            let args: Vec<String> = vec![
                "--edition".into(),
                "2021".into(),
                "--crate-type".into(),
                "lib".into(),
                "--crate-name".into(),
                "soldr_session_endpoint_e2e".into(),
                "--emit=metadata".into(),
                "-C".into(),
                "metadata=sep1".into(),
                "--out-dir".into(),
                "target/debug/deps".into(),
                "src/lib.rs".into(),
            ];
            let mut env: Vec<SessionEnvVar> = soldr_core::core::snapshot_vars()
                .filter(|(k, _)| k != "RUSTUP_TOOLCHAIN")
                .map(|(key, value)| SessionEnvVar { key, value })
                .collect();
            env.push(SessionEnvVar {
                key: "RUSTUP_TOOLCHAIN".into(),
                value: pinned,
            });
            let start = running_process::broker::protocol_v2::SessionStart {
                program: rustc.display().to_string(),
                args,
                cwd: project.display().to_string(),
                env,
                clear_inherited_env: true,
                environment_policy: running_process::broker::protocol_v2::EnvironmentPolicy::Clear
                    as i32,
            };

            let daemon = test_daemon_identity();
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let service = SoldrZccacheService::start(&paths)
                .await
                .expect("start embedded zccache service");
            let service = CompileServiceReadiness::ready_without_events(Arc::new(service));
            let mux = soldr_session_endpoint_mux(daemon);

            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 20);
            let client_fut = async {
                let hello = encode_session_frame(
                    &SessionFrame {
                        kind: Some(session_frame::Kind::Start(start)),
                    },
                    0,
                )
                .expect("encode SessionStart");
                client.write_all(&hello).await.expect("send SessionStart");
                client.flush().await.expect("flush");
                read_until_exit(&mut client).await
            };

            let (handler_res, (stdout, exit)) = kernal_api::rt::tokio::join!(
                serve_session_connection(server, &service, &paths, &mux),
                client_fut
            );
            handler_res.expect("handler serve ok");

            assert_eq!(
                exit.code,
                0,
                "real rustc compile must succeed through the endpoint handler; stdout={}",
                String::from_utf8_lossy(&stdout)
            );
            assert!(
                exit.metadata
                    .contains_key(crate::daemon::session_sink::META_CACHE_OUTCOME),
                "SessionExit.metadata carries cache_outcome"
            );
            assert!(
                exit.metadata
                    .contains_key(crate::daemon::session_sink::META_COMPILE_ID),
                "SessionExit.metadata carries compile_id"
            );
        });
}

#[test]
fn session_endpoint_answers_backend_handle_probe() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let daemon = test_daemon_identity();
            let mux = soldr_session_endpoint_mux(daemon);

            // Keep initialization deliberately unresolved: a broker liveness
            // probe must never await the heavyweight compile service.
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let (service, _publisher) = CompileServiceReadiness::pending_without_events();

            // Build a BackendHandle endpoint probe request: Frame{0xB232, nonce}.
            let nonce = vec![7u8; PROBE_NONCE_BYTES];
            let request_id = 42;
            let probe = Frame::request(BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL, nonce)
                .with_request_id(request_id);
            let probe_bytes = encode_framed(&probe).expect("encode probe request");

            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 16);
            let client_fut = async {
                client.write_all(&probe_bytes).await.expect("send probe");
                client.flush().await.expect("flush");
                // Read the framed reply, then hang up so the handler's next read
                // hits EOF and it returns cleanly.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let reply = loop {
                    if let Some(decoded) =
                        try_decode_framed(&buf).expect("decode framed probe reply")
                    {
                        break decoded.frame;
                    }
                    let n = client.read(&mut chunk).await.expect("read probe reply");
                    assert!(n > 0, "handler closed before answering probe");
                    buf.extend_from_slice(&chunk[..n]);
                };
                client.shutdown().await.ok();
                reply
            };

            let (handler_res, reply) = kernal_api::rt::tokio::join!(
                serve_session_connection(server, &service, &paths, &mux),
                client_fut
            );
            handler_res.expect("handler serve ok");

            assert_eq!(
                reply.payload_protocol, BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL,
                "reply is a BackendHandle probe response"
            );
            assert_eq!(
                reply.request_id, request_id,
                "probe response echoes the request id"
            );
        });
}

/// The compile service can take two minutes to start. A client that gives up in
/// that time must not leave its socket open until then.
#[test]
fn a_client_that_gave_up_during_startup_is_released_at_once() {
    use running_process::broker::protocol_v2::{session_frame, SessionFrame, SessionStart};

    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let mux = soldr_session_endpoint_mux(test_daemon_identity());
            let (service, _never_ready) = CompileServiceReadiness::pending_without_events();
            let start = running_process::broker::session_codec::encode_session_frame(
                &SessionFrame {
                    kind: Some(session_frame::Kind::Start(SessionStart::default())),
                },
                0,
            )
            .expect("encode SessionStart");

            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 16);
            client.write_all(&start).await.expect("send the request");
            let served = serve_session_connection(server, &service, &paths, &mux);
            kernal_api::rt::tokio::pin!(served);
            let limit = std::time::Duration::from_millis(200);
            let waiting = kernal_api::rt::tokio::time::timeout(limit, &mut served).await;
            assert!(waiting.is_err(), "ended while the client was waiting");
            drop(client);
            let limit = std::time::Duration::from_secs(10);
            kernal_api::rt::tokio::time::timeout(limit, &mut served)
                .await
                .expect("the session outlived its client")
                .expect("a client that gave up is not an error");
        });
}

/// Bytes that arrive while the compile service starts are part of the session,
/// not a hang-up.
#[test]
fn a_client_that_sends_more_during_startup_is_not_dropped() {
    use running_process::broker::protocol_v2::{session_frame, SessionFrame, SessionStart};

    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let mux = soldr_session_endpoint_mux(test_daemon_identity());
            let (service, _never_ready) = CompileServiceReadiness::pending_without_events();
            let start = encode_session_frame(
                &SessionFrame {
                    kind: Some(session_frame::Kind::Start(SessionStart::default())),
                },
                0,
            )
            .expect("encode SessionStart");

            let (mut client, server) = kernal_api::rt::tokio::io::duplex(1 << 16);
            client.write_all(&start).await.expect("send the request");
            let served = serve_session_connection(server, &service, &paths, &mux);
            kernal_api::rt::tokio::pin!(served);
            let limit = std::time::Duration::from_millis(200);
            let waiting = kernal_api::rt::tokio::time::timeout(limit, &mut served).await;
            assert!(waiting.is_err(), "ended while the client was waiting");
            client.write_all(b"more").await.expect("send more");
            let waiting = kernal_api::rt::tokio::time::timeout(limit, &mut served).await;
            assert!(waiting.is_err(), "took early bytes for a hang-up");
            drop(client);
            let limit = std::time::Duration::from_secs(10);
            kernal_api::rt::tokio::time::timeout(limit, &mut served)
                .await
                .expect("the session outlived its client")
                .expect("a client that gave up is not an error");
        });
}

/// A unique local-socket name for a test: a filesystem path under `temp` on
/// Unix, a namespaced pipe name on Windows.
fn unique_session_socket(temp: &kernal_api::fs::TemporaryDirectory) -> String {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let _ = temp;
        format!("soldr-session-6d-{}-{}", std::process::id(), nanos)
    } else {
        temp.path().join("session.sock").display().to_string()
    }
}

#[test]
fn session_endpoint_accept_loop_binds_and_dispatches_probe() {
    kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let socket = unique_session_socket(&temp);
            let listener = bind_session_listener(&socket).expect("bind SESSION listener");

            let paths = SoldrPaths::with_root(temp.path().join("root"));
            let service = CompileServiceReadiness::ready_without_events(Arc::new(
                SoldrZccacheService::start(&paths)
                    .await
                    .expect("start embedded zccache service"),
            ));
            let mux = Arc::new(soldr_session_endpoint_mux(test_daemon_identity()));
            let server = kernal_api::rt::tokio::spawn(serve_session_endpoint_with_readiness(
                listener, service, paths, mux,
            ));

            // Dial the real transport (the listener is bound before accept runs,
            // so the connect queues in the backlog).
            let timeout = std::time::Duration::from_secs(10);
            let endpoint = kernal_api::ipc::Endpoint::new(socket).expect("socket name");
            let mut client = kernal_api::ipc::AsyncStream::connect_within(&endpoint, timeout)
                .await
                .expect("connect SESSION endpoint");

            let nonce = vec![9u8; PROBE_NONCE_BYTES];
            let request_id = 77;
            let probe = Frame::request(BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL, nonce)
                .with_request_id(request_id);
            let probe_bytes = encode_framed(&probe).expect("encode probe request");
            client
                .write_all_within(&probe_bytes, timeout)
                .await
                .expect("send probe");
            client.flush_within(timeout).await.expect("flush");

            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let reply = loop {
                if let Some(decoded) = try_decode_framed(&buf).expect("decode framed probe reply") {
                    break decoded.frame;
                }
                let n = client
                    .read_within(&mut chunk, timeout)
                    .await
                    .expect("read probe reply");
                assert!(n > 0, "endpoint closed before answering probe");
                buf.extend_from_slice(&chunk[..n]);
            };

            assert_eq!(
                reply.payload_protocol, BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL,
                "reply is a BackendHandle probe response"
            );
            assert_eq!(reply.request_id, request_id, "probe response echoes id");

            server.abort();
        });
}

/// Fake-broker half of one `SCM_RIGHTS` handoff: sends the descriptor plus
/// token prelude, writes the framed `HandoffOffer`, and reports how long the
/// daemon took to acknowledge -- or `None` when no ACK arrived inside `deadline`.
fn broker_handoff_ack_latency_within(
    handoff_endpoint: &str,
    deadline: std::time::Duration,
) -> std::io::Result<Option<std::time::Duration>> {
    use prost::Message as _;
    use running_process::broker::protocol::{HandoffAck, HandoffOffer};
    use running_process::broker::server::handoff::handoff_offer_frame;
    use running_process::broker::server::HANDOFF_TOKEN_BYTES;
    use std::io::{Read as _, Write as _};

    let token = [7u8; HANDOFF_TOKEN_BYTES];
    let started = std::time::Instant::now();
    let (mut control, _client_peer) =
        crate::platform::ipc::handoff::send_test_handoff_descriptor(handoff_endpoint, &token)?;
    let service_name = crate::core::EnvKey::RunningProcessBrokerV1ServiceName
        .var()
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            crate::daemon::backend_handle_adoption::SOLDR_DAEMON_SERVICE_NAME.to_string()
        });
    let offer = HandoffOffer {
        handle_value: 0,
        token: token.to_vec(),
        service_name,
        correlation_id: 41,
    };
    let bytes = encode_framed(&handoff_offer_frame(&offer)).expect("encode offer");
    control.write_all(&bytes)?;
    control.flush()?;

    // The sync stream has no read timeout; bound the wait with a channel.
    let (ack_tx, ack_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if let Ok(Some(decoded)) = try_decode_framed(&buf) {
                let _ = ack_tx.send(decoded.frame);
                return;
            }
            match control.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    });
    match ack_rx.recv_timeout(deadline) {
        Ok(frame) => {
            let ack = HandoffAck::decode(frame.payload.as_slice()).expect("decode ack");
            assert!(
                ack.accepted,
                "daemon rejected the handoff: {}",
                ack.error_detail
            );
            assert_eq!(ack.token, token.to_vec(), "ack echoes the offer token");
            assert_eq!(ack.correlation_id, 41, "ack echoes the correlation id");
            Ok(Some(started.elapsed()))
        }
        Err(_) => Ok(None),
    }
}

/// Holds the compile runtime's workers parked until dropped.
struct ParkedWorkers {
    release: Arc<std::sync::Barrier>,
}

impl Drop for ParkedWorkers {
    fn drop(&mut self) {
        self.release.wait();
    }
}

/// Park every worker of `runtime` in a synchronous wait -- the shape of the
/// embedded cache's store-lock and materialization stalls -- and prove it
/// took: a fresh task must fail to run within 500 ms. The workers stay parked
/// until the returned guard is dropped.
///
/// soldr#3965: deterministic. Each stall task is spawned only after the
/// previous one reported that it holds a worker, so the next one can only run
/// on a free worker (spawn order is not scheduling order, and a batch of
/// spawns can queue behind a worker that is about to block). Readiness is a
/// signal, not a polling deadline, and the release is the guard, not a sleep
/// that could expire before the test finishes on a loaded runner.
fn saturate_runtime_workers(
    runtime: &kernal_api::rt::tokio::runtime::Runtime,
    workers: usize,
) -> ParkedWorkers {
    let release = Arc::new(std::sync::Barrier::new(workers + 1));
    for _ in 0..workers {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let release = Arc::clone(&release);
        runtime.spawn(async move {
            let _ = started_tx.send(());
            release.wait();
        });
        started_rx
            .recv()
            .expect("stall task dropped its readiness signal without starting");
    }
    let parked = ParkedWorkers { release };
    let probe = runtime.spawn(async {});
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        !probe.is_finished(),
        "premise: the compile runtime's workers must all be parked for this test to mean anything"
    );
    parked
}

/// soldr#3102: the broker gives the daemon `DEFAULT_HANDOFF_ACK_DEADLINE`
/// (5 s) to acknowledge a passed connection and relinquishes it on expiry.
/// The wrapper then fails with `Connection reset by peer` although broker,
/// daemon, and client are all alive. The daemon must therefore acknowledge
/// handoffs even when every compile-runtime worker is parked in a
/// synchronous cache-hit wait.
///
/// Negative control first: a handoff endpoint served *on* the saturated
/// compile runtime produces no ACK inside the budget -- the exact failure.
/// Then the control plane: bound on its own runtime, the same handoff is
/// acknowledged well inside the budget while the compile runtime stays
/// parked.
#[test]
fn handoff_ack_does_not_wait_for_a_saturated_compile_runtime() {
    use running_process::broker::server::DEFAULT_HANDOFF_ACK_DEADLINE;

    const WORKERS: usize = 2;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let (readiness, _publisher) = CompileServiceReadiness::pending_without_events();
    let mux = Arc::new(soldr_session_endpoint_mux(test_daemon_identity()));

    // The Windows transport is DuplicateHandle; the descriptor fixture
    // reports Unsupported there and the test has nothing to drive.
    let probe_endpoint = handoff_endpoint_path(&unique_session_socket(&temp));
    if matches!(
        crate::platform::ipc::handoff::send_test_handoff_descriptor(
            &probe_endpoint,
            &[0u8; running_process::broker::server::HANDOFF_TOKEN_BYTES],
        ),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported
    ) {
        eprintln!("skipping: descriptor handoff is not the transport on this host");
        return;
    }

    let compile_runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .build()
        .expect("compile runtime");

    // Negative control: the pre-#3102 arrangement, endpoint on the compile
    // runtime. Bind while the workers are free, then park them.
    let shared_endpoint = temp
        .path()
        .join("shared.handoff.sock")
        .display()
        .to_string();
    let shared_listener = compile_runtime
        .block_on(async { bind_session_listener(&shared_endpoint) })
        .expect("bind shared-runtime handoff endpoint");
    let _shared_task = compile_runtime.spawn(serve_handoff_endpoint_with_readiness(
        shared_listener,
        readiness.clone(),
        paths.clone(),
        Arc::clone(&mux),
        compile_runtime.handle().clone(),
    ));
    let parked = saturate_runtime_workers(&compile_runtime, WORKERS);
    // Negative control: workers are barrier-parked, so a short bounded wait
    // proves no ACK arrives without stalling the test for the full 5s deadline.
    let shared_latency =
        broker_handoff_ack_latency_within(&shared_endpoint, std::time::Duration::from_millis(300))
            .expect("drive shared handoff");
    assert!(
        shared_latency.is_none(),
        "control: a handoff served on the saturated compile runtime must miss the \
         broker's ACK deadline, got {shared_latency:?}"
    );

    // The fix: the control plane binds and acknowledges on its own runtime
    // while the compile runtime is still parked.
    let isolated_endpoint = temp
        .path()
        .join("isolated.handoff.sock")
        .display()
        .to_string();
    let control_plane = spawn_handoff_control_plane(
        isolated_endpoint.clone(),
        readiness,
        paths,
        mux,
        compile_runtime.handle().clone(),
    )
    .expect("bind control-plane handoff endpoint");
    let latency =
        broker_handoff_ack_latency_within(&isolated_endpoint, DEFAULT_HANDOFF_ACK_DEADLINE)
            .expect("drive isolated handoff")
            .expect("the control plane must acknowledge inside the broker's ACK deadline");
    assert!(
        latency < DEFAULT_HANDOFF_ACK_DEADLINE / 2,
        "ACK latency {latency:?} must not track the compile runtime stall"
    );

    control_plane.abort();
    drop(parked);
    compile_runtime.shutdown_background();
}

/// Dial `socket` with a blocking client, send one `BackendHandle` probe and
/// report whether a probe reply arrives inside `budget` -- the broker's
/// readiness probe (soldr#4902).
fn session_probe_answered_within(socket: &str, budget: std::time::Duration) -> bool {
    use std::io::{Read, Write};
    let mut stream =
        crate::platform::ipc::connect::connect_unix(std::path::Path::new(socket), budget, budget)
            .expect("connect");
    let probe = Frame::request(
        BACKEND_HANDLE_PROBE_PAYLOAD_PROTOCOL,
        vec![5u8; PROBE_NONCE_BYTES],
    )
    .with_request_id(9);
    stream
        .write_all(&encode_framed(&probe).expect("encode probe"))
        .unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if try_decode_framed(&buf).expect("decode").is_some() {
            return true;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// soldr#4902: the broker's readiness probe dials the SESSION endpoint with a
/// 500 ms budget. With every compile-runtime worker parked, an accept loop on
/// that runtime never answers (and abandoned probe connections pile into the
/// listen backlog until `connect` itself blocks). The SESSION control plane
/// must answer probes while the compile runtime stays parked.
///
/// Negative control first: the pre-fix arrangement, served on the compile
/// runtime, gets no reply.
#[test]
fn session_probe_does_not_wait_for_a_saturated_compile_runtime() {
    const WORKERS: usize = 2;
    let probe_budget = std::time::Duration::from_secs(2);
    // Windows has no synchronous Unix-stream client; the probe cannot be driven.
    if matches!(
        crate::platform::ipc::connect::connect_unix(
            std::path::Path::new("session-probe-capability"),
            probe_budget,
            probe_budget,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported
    ) {
        eprintln!("skipping: no synchronous Unix-stream client on this host");
        return;
    }
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let (readiness, _publisher) = CompileServiceReadiness::pending_without_events();
    let mux = Arc::new(soldr_session_endpoint_mux(test_daemon_identity()));
    let compile_runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .build()
        .expect("compile runtime");

    let shared = temp
        .path()
        .join("shared.session.sock")
        .display()
        .to_string();
    let shared_listener = compile_runtime
        .block_on(async { bind_session_listener(&shared) })
        .expect("bind shared-runtime SESSION endpoint");
    let _shared_task = compile_runtime.spawn(serve_session_endpoint_with_readiness(
        shared_listener,
        readiness.clone(),
        paths.clone(),
        Arc::clone(&mux),
    ));
    let parked = saturate_runtime_workers(&compile_runtime, WORKERS);
    let negative_probe_budget = std::time::Duration::from_millis(300);
    assert!(
        !session_probe_answered_within(&shared, negative_probe_budget),
        "control: a SESSION endpoint served on the saturated compile runtime must not answer"
    );

    let isolated = temp
        .path()
        .join("isolated.session.sock")
        .display()
        .to_string();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("control-plane runtime");
    let listener = {
        let _enter = runtime.enter();
        bind_session_listener(&isolated).expect("bind control-plane SESSION endpoint")
    };
    let control_plane = spawn_session_control_plane(
        SessionControlListener::new(runtime, listener),
        readiness,
        paths,
        mux,
        compile_runtime.handle().clone(),
    )
    .expect("start SESSION control plane");
    assert!(
        session_probe_answered_within(&isolated, probe_budget),
        "the SESSION control plane must answer the probe while the compile runtime is parked"
    );

    control_plane.abort();
    drop(parked);
    compile_runtime.shutdown_background();
}

/// A `connect(2)` that gets as far as the listener. A dropped listener leaves
/// its socket file behind and answers `ECONNREFUSED`.
fn dial(socket: &str) -> std::io::Result<()> {
    let budget = std::time::Duration::from_secs(2);
    crate::platform::ipc::connect::connect_unix(std::path::Path::new(socket), budget, budget)
        .map(drop)
}

/// A daemon that ran out of descriptors must keep its listeners. `accept()`
/// returning `EMFILE` used to end both data-plane accept loops for good, while
/// the process stayed alive holding `root-owner.lock`: every later compile was
/// refused until someone killed the daemon.
#[test]
fn accept_loops_survive_descriptor_exhaustion() {
    let isolated = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    if let Some(child) = crate::daemon::accept_retry::tests::in_own_process(
        "daemon::session_endpoint::tests::accept_loops_survive_descriptor_exhaustion",
        isolated.path(),
    ) {
        assert_eq!(
            child.exit_code,
            0,
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    use crate::platform::process::open_files::{open_file_limits, set_open_file_soft_limit};
    let Ok((original_soft, _)) = open_file_limits() else {
        eprintln!("skipping: this host has no open-file limit to exhaust");
        return;
    };
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("root"));
    let (readiness, _publisher) = CompileServiceReadiness::pending_without_events();
    let mux = Arc::new(soldr_session_endpoint_mux(test_daemon_identity()));
    let compile_runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("compile runtime");
    let session = temp.path().join("s.session.sock").display().to_string();
    let handoff = temp.path().join("s.handoff.sock").display().to_string();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("control-plane runtime");
    let listener = {
        let _enter = runtime.enter();
        bind_session_listener(&session).expect("bind SESSION endpoint")
    };
    let handoff_plane = spawn_handoff_control_plane(
        handoff.clone(),
        readiness.clone(),
        paths.clone(),
        Arc::clone(&mux),
        compile_runtime.handle().clone(),
    )
    .expect("start handoff control plane");
    let session_plane = spawn_session_control_plane(
        SessionControlListener::new(runtime, listener),
        readiness,
        paths,
        mux,
        compile_runtime.handle().clone(),
    )
    .expect("start SESSION control plane");
    dial(&session).expect("SESSION endpoint serves before exhaustion");
    dial(&handoff).expect("handoff endpoint serves before exhaustion");

    let filler_path = temp.path().join("filler");
    std::fs::write(&filler_path, b"x").expect("filler file");
    for socket in [&session, &handoff] {
        set_open_file_soft_limit(256).expect("lower the soft limit");
        let mut fillers = Vec::new();
        while let Ok(file) = std::fs::File::open(&filler_path) {
            fillers.push(file);
        }
        // One free slot: the client takes it, so `accept` has none.
        drop(fillers.pop());
        let queued = dial(socket);
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(fillers);
        set_open_file_soft_limit(original_soft).expect("restore the soft limit");
        queued.expect("the connection reaches the backlog");
    }
    std::thread::sleep(std::time::Duration::from_millis(1500));

    dial(&session).expect("SESSION endpoint must still serve after EMFILE");
    dial(&handoff).expect("handoff endpoint must still serve after EMFILE");
    session_plane.abort();
    handoff_plane.abort();
    compile_runtime.shutdown_background();
}
