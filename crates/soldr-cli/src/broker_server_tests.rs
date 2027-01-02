//! Unit coverage split from `broker_server.rs` for the soldr#2493 1,000-line
//! production-source ceiling.

use super::*;

#[test]
fn shutdown_signal_survives_before_accept_loop_waits() {
    let shutdown = crate::daemon::shutdown_signal::ShutdownSignal::default();
    request_shutdown(&shutdown);

    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            kernal_api::rt::tokio::time::timeout(
                std::time::Duration::from_millis(100),
                shutdown.wait(),
            )
            .await
            .expect("an early shutdown signal must survive until someone waits");
        });
}

/// soldr#3158: `serve_loop` fans one signal out to the accept loop, the route
/// reaper, and the RSS watchdog. Signalling it with `Notify::notify_one()`
/// reached exactly one of them -- the reaper, which registers first -- so the
/// accept loop that owns the process exit never broke and every
/// `soldr broker stop` fell through to its force-kill deadline.
#[test]
fn shutdown_request_reaches_every_serve_loop_waiter() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let shutdown = Arc::new(crate::daemon::shutdown_signal::ShutdownSignal::default());
    let woken = Arc::new(AtomicUsize::new(0));

    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            // One per loop `serve_loop` parks on this signal.
            let waiters: Vec<_> = ["accept", "route-reaper", "rss-watchdog"]
                .into_iter()
                .map(|_| {
                    let shutdown = Arc::clone(&shutdown);
                    let woken = Arc::clone(&woken);
                    kernal_api::rt::tokio::spawn(async move {
                        shutdown.wait().await;
                        woken.fetch_add(1, Ordering::Release);
                    })
                })
                .collect();
            kernal_api::rt::tokio::task::yield_now().await;

            request_shutdown(&shutdown);

            for waiter in waiters {
                kernal_api::rt::tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
                    .await
                    .expect("one shutdown request must reach every serve_loop waiter")
                    .expect("waiter task must not panic");
            }
        });

    assert_eq!(woken.load(std::sync::atomic::Ordering::Acquire), 3);
}

#[test]
fn direct_handoff_eligibility_requires_platform_capability_and_token() {
    use running_process::broker::capabilities::CAP_HANDLE_PASSING;

    assert_eq!(
        direct_handoff_eligible(CAP_HANDLE_PASSING, &[1]),
        crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows
    );
    assert!(!direct_handoff_eligible(0, &[1]));
    assert!(!direct_handoff_eligible(CAP_HANDLE_PASSING, &[]));
}

#[test]
fn windows_handoff_ready_uses_async_original_pipe() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        return;
    }
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let endpoint = format!(
                "soldr-handoff-ready-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            );
            let listener = create_listener(&endpoint).expect("named-pipe listener");
            let client_name =
                running_process::broker::server::singleton_bind::wrap_socket_name(&endpoint)
                    .expect("named-pipe name");

            let server = async {
                let mut stream = listener.accept().await.expect("accept client");
                let duplicated = duplicate_handoff_stream(&stream)
                    .expect("duplicate overlapped named-pipe handle for handoff");
                drop(duplicated);

                let ack = running_process::broker::protocol::HandoffAck {
                    token: vec![1, 2, 3, 4],
                    accepted: true,
                    error_detail: String::new(),
                    correlation_id: 42,
                };
                write_handoff_ready_async(&mut stream, &ack)
                    .await
                    .expect("write ready event asynchronously on original pipe");
            };
            let client = async {
                let mut stream = crate::platform::ipc::connect::connect_local_socket(client_name)
                    .await
                    .expect("connect client");
                let body = read_frame_async(&mut stream)
                    .await
                    .expect("read ready event");
                let frame = Frame::decode(body.as_slice()).expect("decode ready frame");
                let ack =
                    running_process::broker::protocol::HandoffAck::decode(frame.payload.as_slice())
                        .expect("decode handoff acknowledgement");
                assert!(ack.accepted);
                assert_eq!(ack.correlation_id, 42);
                assert_eq!(ack.token, vec![1, 2, 3, 4]);
            };

            kernal_api::rt::tokio::join!(server, client);
        });
}

#[test]
fn broker_instance_identity_includes_the_complete_image_digest() {
    let first = format_broker_instance_id("0.9.0", &"a".repeat(64));
    let second = format_broker_instance_id("0.9.0", &"b".repeat(64));
    assert_ne!(first, second, "same-version images must not alias");
    assert!(first.ends_with(&"a".repeat(64)));
}

#[test]
fn route_heartbeat_stays_inside_the_client_silence_budget() {
    assert_eq!(
        route_progress_heartbeat_interval(Duration::from_secs(5)),
        Duration::from_secs(1)
    );
    assert_eq!(
        route_progress_heartbeat_interval(Duration::from_millis(30)),
        Duration::from_millis(10)
    );
    assert!(
        route_progress_heartbeat_interval(Duration::from_millis(30)) < Duration::from_millis(30)
    );
}

#[test]
fn progress_and_attestation_are_protobuf_roundtrips() {
    let progress = RouteProgress {
        stage: "spawn".into(),
        attempt: 3,
        elapsed_ms: 42,
        latest_result: "waiting".into(),
        retry_after_ms: 7,
    };
    assert_eq!(
        RouteProgress::decode(progress.encode_to_vec().as_slice()).unwrap(),
        progress
    );
    let bytes = client_host_attestation();
    let attestation = ClientHostAttestation::decode(bytes.as_slice()).unwrap();
    assert!(!attestation.machine_id.is_empty());
    assert!(!attestation.boot_id.is_empty());
}

#[test]
fn deadline_env_values_are_positive_and_have_contract_defaults() {
    let deadlines = BrokerDeadlines::from_env();
    assert!(!deadlines.first_response.is_zero());
    assert!(!deadlines.progress_silence.is_zero());
    assert!(!deadlines.route_ceiling.is_zero());
}

#[test]
fn mismatched_machine_attestation_is_refused_as_shared_home() {
    let hello = Hello {
        client_lib_name: "soldr".into(),
        peer_attestation_nonce: ClientHostAttestation {
            machine_id: "another-machine".into(),
            boot_id: "another-boot".into(),
        }
        .encode_to_vec(),
        ..Default::default()
    };
    let request = Frame::request(CONTROL_PAYLOAD_PROTOCOL, hello.encode_to_vec());
    let reply = validate_client_host(&request).expect("foreign machine must be refused");
    let Some(hello_reply::Result::Refused(refused)) = reply.result else {
        panic!("expected refusal");
    };
    assert_eq!(
        ErrorCode::try_from(refused.code),
        Ok(ErrorCode::ErrorPeerRejected)
    );
    assert!(refused.reason.contains("shared Soldr home"));
    assert!(refused.details.contains_key("client_machine_id"));
    assert!(refused.details.contains_key("broker_machine_id"));
}

#[test]
fn macos_listener_restricts_socket_permissions_after_bind() {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::MacOs {
        return;
    }

    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let socket = temp.path().join("soldr-broker.sock");
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _context = runtime.enter();
    let listener = create_listener(socket.to_str().expect("UTF-8 socket path"))
        .expect("macOS broker listener");
    let mode = crate::platform::fs::permissions::mode(&socket).expect("socket mode") & 0o777;
    assert_eq!(mode, 0o600);
    drop(listener);
}

#[test]
fn in_flight_launch_refusal_retries_within_fifty_ms() {
    let ceiling =
        crate::broker_retry::effective_retry_after_ms("backend spawn already in progress", 1_000);
    assert_eq!(ceiling, crate::broker_retry::IN_FLIGHT_LAUNCH_RETRY_MAX_MS);
    for _ in 0..500 {
        let delay = route_retry_delay(ceiling);
        assert!(delay <= Duration::from_millis(50), "{delay:?}");
    }
}

#[test]
fn other_rate_limited_refusals_keep_the_server_hint() {
    assert_eq!(
        crate::broker_retry::effective_retry_after_ms("backend spawn budget exhausted", 1_000),
        1_000
    );
}

#[test]
fn wait_for_dead_or_zombie_route_prune_waits_for_reap_and_bounds_on_budget() {
    // 1. Live route (no dead PID) returns on the first check without sleeping.
    let mut checks = 0usize;
    wait_for_dead_or_zombie_route_prune(
        || {
            checks += 1;
            None
        },
        Duration::from_millis(200),
        Duration::from_millis(5),
    );
    assert_eq!(checks, 1);

    // 2. Zombie PID that gets reaped on the third poll stops immediately once pruned.
    let mut checks = 0usize;
    wait_for_dead_or_zombie_route_prune(
        || {
            checks += 1;
            (checks < 3).then_some(4242)
        },
        Duration::from_millis(500),
        Duration::from_millis(5),
    );
    assert_eq!(checks, 3);

    // 3. Unreapable zombie is bounded by the wait budget.
    let mut checks = 0usize;
    let started = Instant::now();
    wait_for_dead_or_zombie_route_prune(
        || {
            checks += 1;
            Some(4242)
        },
        Duration::from_millis(40),
        Duration::from_millis(5),
    );
    assert!(checks >= 2);
    assert!(started.elapsed() >= Duration::from_millis(35));
}

fn test_broker_state() -> Arc<BrokerState> {
    Arc::new(BrokerState {
        instance_id: "test-instance".into(),
        loader: CombinedServiceDefinitionLoader::new(std::env::temp_dir()),
        registry: Arc::new(Mutex::new(BackendRegistry::new())),
        spawn_coordinator: Mutex::new(SpawnCoordinator::new()),
        launcher: crate::broker_launcher::SoldrBackendLauncher::new(),
        started_at: Instant::now(),
        connections_open: AtomicU64::new(0),
        fd_guard: FdPressureGuard::default(),
        route_owners: Arc::new(crate::platform::sync::Mutex::new(
            crate::broker_reaper::RouteOwnership::new(),
        )),
    })
}

/// soldr#4902: while a route/reaper thread holds the registry lock, admin and
/// handoff lookups must wait on the blocking pool, not park the runtime's
/// workers. With only two workers, four parked lookups used to leave nothing
/// to accept a connection or write a progress frame, and the client timed out
/// with `[no progress received]`.
#[test]
fn registry_waiters_never_park_every_runtime_worker() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let state = test_broker_state();
    let held = Arc::clone(&state.registry);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = held.lock().unwrap();
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();

    let outcome = runtime.block_on(async {
        let mut waiters = Vec::new();
        for index in 0..4 {
            let state = Arc::clone(&state);
            waiters.push(tokio::spawn(async move {
                if index % 2 == 0 {
                    state.snapshot_off_worker().await.map(|_| ())
                } else {
                    state
                        .instance_for_route_off_worker("svc", "1", "pipe")
                        .await
                        .map(|_| ())
                }
            }));
        }
        // Stands in for the accept loop and a first progress frame: it must
        // still run while all four lookups are blocked on the registry.
        let probe = tokio::time::timeout(Duration::from_secs(2), tokio::spawn(async { 7 })).await;
        release_tx.send(()).unwrap();
        for waiter in waiters {
            waiter.await.expect("join").expect("lookup");
        }
        probe
    });
    holder.join().unwrap();
    assert_eq!(outcome.expect("workers stayed free").unwrap(), 7);
}

fn unique_test_socket_path(temp: &std::path::Path, stem: &str) -> String {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        format!("soldr-broker-test-{stem}-{}-{nanos}", std::process::id())
    } else {
        temp.join(stem).to_string_lossy().into_owned()
    }
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn answer_probe(
    mut stream: local_socket::Stream,
    mux: &crate::daemon::session_endpoint::SessionMux,
) {
    use kernal_api::rt::tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use running_process::broker::backend_sdk::MuxPoll;

    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match mux.poll(&buf).expect("mux poll") {
            MuxPoll::NeedMoreBytes => {
                let n = stream.read(&mut chunk).await.expect("read probe");
                assert!(n > 0, "probe client disconnected early");
                buf.extend_from_slice(&chunk[..n]);
            }
            MuxPoll::ProbeAnswered { reply, .. } => {
                stream.write_all(&reply).await.expect("write probe reply");
                stream.flush().await.expect("flush probe reply");
                return;
            }
            other => panic!("unexpected mux poll during probe: {other:?}"),
        }
    }
}

async fn register_verified_test_backend(
    service_name: &str,
    service_version: &str,
    session_socket: &str,
) -> running_process::broker::backend_handle::BackendHandle {
    register_verified_test_process(
        service_name,
        service_version,
        session_socket,
        std::process::id(),
    )
    .await
}

/// `pid` must run this test binary; the endpoint is answered on its behalf.
async fn register_verified_test_process(
    service_name: &str,
    service_version: &str,
    session_socket: &str,
    pid: u32,
) -> running_process::broker::backend_handle::BackendHandle {
    use running_process::broker::backend_handle::{BackendHandle, DaemonProcess};
    use running_process::broker::protocol::Endpoint;

    let endpoint = Endpoint {
        namespace_id: "shared".into(),
        path: session_socket.to_string(),
    };
    let mut daemon = DaemonProcess::current_process(endpoint.clone(), Some(30))
        .expect("current_process daemon identity");
    daemon.pid = pid;
    let mux = crate::daemon::session_endpoint::soldr_session_endpoint_mux(daemon.clone());
    let listener = create_listener(session_socket).expect("bind probe listener");
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    let responder = tokio::spawn(async move {
        let _ = ready_tx.send(());
        let stream = listener.accept().await.expect("accept probe");
        answer_probe(stream, &mux).await;
    });

    ready_rx.await.expect("responder scheduled");
    let svc = service_name.to_string();
    let ver = service_version.to_string();
    let handle = tokio::task::spawn_blocking(move || {
        BackendHandle::probe_with_service(svc, ver, &endpoint, &daemon)
            .expect("probe verified test backend")
    })
    .await
    .expect("join probe");
    responder.await.expect("join responder");
    handle
}

/// soldr#4988: when the daemon's private control endpoint cannot be dialed,
/// `handle_daemon_control_tunnel` must return `DaemonControlTunnelReply { accepted: false, ... }`
/// instead of accepting first and dropping the stream with 0 bytes (`UnexpectedEof`).
#[test]
fn control_tunnel_predial_refuses_unreachable_backend_instead_of_accepting_then_eof() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let session_socket = unique_test_socket_path(temp.path(), "d-ctrl-fail.session.sock");
    let broker_socket = unique_test_socket_path(temp.path(), "broker-ctrl-fail.sock");
    let service_name = "test-ctrl-unreachable";

    runtime.block_on(async {
        let handle = register_verified_test_backend(service_name, "0.9.0", &session_socket).await;
        // Leave the sibling `.control.sock` unbound so dialing it fails while
        // the backend process itself (this test process) is still alive.
        let state = test_broker_state();
        state
            .registry
            .lock()
            .unwrap()
            .insert(BrokerInstanceKey::Shared, handle);

        let listener = create_listener(&broker_socket).expect("bind broker test socket");
        let client_name =
            running_process::broker::server::singleton_bind::wrap_socket_name(&broker_socket)
                .expect("client name");
        let host = running_process::broker::host_identity::current();
        let req_frame = Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Request as i32,
            payload_protocol: DAEMON_CONTROL_PAYLOAD_PROTOCOL,
            payload: DaemonControlTunnelRequest {
                service_name: service_name.into(),
                machine_id: host.machine_id,
                boot_id: host.boot_id,
            }
            .encode_to_vec(),
            request_id: 99,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: String::new(),
            tracestate: String::new(),
        };

        let server_state = Arc::clone(&state);
        let server_req = req_frame.clone();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept broker client");
            handle_daemon_control_tunnel(stream, server_req, server_state).await
        });

        let mut client = crate::platform::ipc::connect::connect_local_socket(client_name)
            .await
            .expect("connect broker client");
        let reply_bytes = read_frame_async(&mut client)
            .await
            .expect("read control tunnel reply");
        let reply_frame = Frame::decode(reply_bytes.as_slice()).expect("decode reply frame");
        assert_eq!(reply_frame.request_id, 99);
        assert_eq!(
            reply_frame.payload_protocol,
            DAEMON_CONTROL_PAYLOAD_PROTOCOL
        );
        let reply =
            DaemonControlTunnelReply::decode(reply_frame.payload.as_slice()).expect("decode reply");
        assert!(
            !reply.accepted,
            "control tunnel must refuse before accept when backend control socket is unreachable"
        );
        assert!(
            !reply.error_detail.is_empty(),
            "refusal must include the dial error detail"
        );
        assert!(
            !reply.not_running,
            "live daemon whose control socket rejected/busy-failed must not be reported as not_running"
        );
        server
            .await
            .expect("server join")
            .expect("handler should complete cleanly after writing refusal");
    });
}

/// soldr#4988 happy path: when the private control socket is listening,
/// `handle_daemon_control_tunnel` pre-dials it, replies `accepted: true`, and
/// relays bytes bidirectionally.
#[test]
fn control_tunnel_predial_accepts_and_relays_live_backend() {
    assert_control_tunnel_relays("late", false);
}

/// Bytes that arrive during the route lookup are part of the tunnel. They must
/// reach the daemon, and must not pass for a hang-up.
#[test]
fn control_tunnel_keeps_bytes_sent_before_its_reply() {
    assert_control_tunnel_relays("early", true);
}

fn assert_control_tunnel_relays(label: &str, send_before_reply: bool) {
    use kernal_api::rt::tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let session_socket =
        unique_test_socket_path(temp.path(), &format!("d-ctrl-{label}.session.sock"));
    let control_socket = private_control_endpoint_from_session(&session_socket);
    let broker_socket = unique_test_socket_path(temp.path(), &format!("broker-ctrl-{label}.sock"));
    let service_name = "test-ctrl-live";

    runtime.block_on(async {
        let handle = register_verified_test_backend(service_name, "0.9.0", &session_socket).await;
        let state = test_broker_state();
        state
            .registry
            .lock()
            .unwrap()
            .insert(BrokerInstanceKey::Shared, handle);

        let control_listener = create_listener(&control_socket).expect("bind control socket");
        let backend_task = tokio::spawn(async move {
            let mut stream = control_listener.accept().await.expect("accept backend");
            let mut buf = [0_u8; 4];
            stream.read_exact(&mut buf).await.expect("read ping");
            assert_eq!(&buf, b"ping");
            stream.write_all(b"pong").await.expect("write pong");
            stream.flush().await.expect("flush pong");
        });

        let listener = create_listener(&broker_socket).expect("bind broker socket");
        let client_name =
            running_process::broker::server::singleton_bind::wrap_socket_name(&broker_socket)
                .expect("client name");
        let host = running_process::broker::host_identity::current();
        let req_frame = Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Request as i32,
            payload_protocol: DAEMON_CONTROL_PAYLOAD_PROTOCOL,
            payload: DaemonControlTunnelRequest {
                service_name: service_name.into(),
                machine_id: host.machine_id,
                boot_id: host.boot_id,
            }
            .encode_to_vec(),
            request_id: 101,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: String::new(),
            tracestate: String::new(),
        };

        let mut client = crate::platform::ipc::connect::connect_local_socket(client_name)
            .await
            .expect("connect broker client");
        if send_before_reply {
            client.write_all(b"ping").await.expect("write early ping");
            client.flush().await.expect("flush early ping");
        }
        let server_state = Arc::clone(&state);
        let server_req = req_frame.clone();
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept broker client");
            handle_daemon_control_tunnel(stream, server_req, server_state).await
        });

        let reply_bytes = read_frame_async(&mut client)
            .await
            .expect("read control tunnel reply");
        let reply_frame = Frame::decode(reply_bytes.as_slice()).expect("decode reply frame");
        let reply =
            DaemonControlTunnelReply::decode(reply_frame.payload.as_slice()).expect("decode reply");
        assert!(reply.accepted, "live control socket must be accepted");

        if !send_before_reply {
            client.write_all(b"ping").await.expect("write ping");
            client.flush().await.expect("flush ping");
        }
        let mut resp = [0_u8; 4];
        client.read_exact(&mut resp).await.expect("read pong");
        assert_eq!(&resp, b"pong");
        drop(client);

        backend_task.await.expect("backend join");
        let _ = server.await.expect("server join");
    });
}

fn test_broker_state_with_loader(service_dir: std::path::PathBuf) -> Arc<BrokerState> {
    Arc::new(BrokerState {
        instance_id: "test-instance".into(),
        loader: CombinedServiceDefinitionLoader::new(service_dir),
        registry: Arc::new(Mutex::new(BackendRegistry::new())),
        spawn_coordinator: Mutex::new(SpawnCoordinator::new()),
        launcher: crate::broker_launcher::SoldrBackendLauncher::new(),
        started_at: Instant::now(),
        connections_open: AtomicU64::new(0),
        fd_guard: FdPressureGuard::default(),
        route_owners: Arc::new(crate::platform::sync::Mutex::new(
            crate::broker_reaper::RouteOwnership::new(),
        )),
    })
}

async fn send_hello_and_observe_fallback(
    client: &mut local_socket::Stream,
    service_name: &str,
    service_version: &str,
) -> (bool, bool) {
    use running_process::broker::capabilities::CAP_HANDLE_PASSING;

    let hello = Hello {
        client_min_protocol: ENVELOPE_VERSION as u32,
        client_max_protocol: ENVELOPE_VERSION as u32,
        service_name: service_name.into(),
        wanted_version: service_version.into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        request_id: "test-dead-relay".into(),
        peer_pid: std::process::id(),
        client_lib_name: "soldr".into(),
        client_lib_version: env!("CARGO_PKG_VERSION").into(),
        peer_attestation_nonce: client_host_attestation(),
        client_capabilities: CAP_HANDLE_PASSING,
        ..Default::default()
    };
    let hello_frame = Frame {
        envelope_version: PROTOCOL_VERSION,
        kind: FrameKind::Request as i32,
        payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
        payload: hello.encode_to_vec(),
        request_id: 77,
        payload_encoding: PayloadEncoding::None as i32,
        deadline_unix_ms: 0,
        traceparent: String::new(),
        tracestate: String::new(),
    };
    write_frame_async(client, &hello_frame)
        .await
        .expect("send Hello");

    let mut saw_negotiated = false;
    let mut saw_handoff_fallback_ack = false;
    loop {
        match read_frame_async(client).await {
            Ok(body) => {
                let frame = Frame::decode(body.as_slice()).expect("decode frame");
                if frame.payload_protocol == ROUTE_PROGRESS_PAYLOAD_PROTOCOL {
                    continue;
                }
                if frame.payload_protocol == CONTROL_PAYLOAD_PROTOCOL {
                    let reply =
                        HelloReply::decode(frame.payload.as_slice()).expect("decode HelloReply");
                    assert!(
                        matches!(reply.result, Some(hello_reply::Result::Negotiated(_))),
                        "expected Negotiated reply, got {reply:?}"
                    );
                    saw_negotiated = true;
                    continue;
                }
                if frame.payload_protocol
                    == running_process::broker::protocol::HANDOFF_PAYLOAD_PROTOCOL
                {
                    saw_handoff_fallback_ack = true;
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                break;
            }
            Err(error) => panic!("unexpected read error from broker: {error}"),
        }
    }
    (saw_negotiated, saw_handoff_fallback_ack)
}

/// soldr#5008: when direct handoff falls back to proxy relay and the backend
/// SESSION socket is dead, the broker must pre-dial before writing
/// `HandoffAck { accepted: false }`, evict the stale backend from
/// `state.registry`, and close cleanly without claiming proxy fallback succeeded.
#[test]
fn handoff_fallback_predial_evicts_dead_backend_without_sending_fallback_ack() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let service_dir = temp.path().join("services");
    let paths = crate::core::SoldrPaths::with_root(temp.path().join("soldr-root"));
    let exe = std::env::current_exe().expect("current_exe");
    let installed = crate::daemon::service_definition::install_service_definition_to_dir_for_paths(
        &service_dir,
        &paths,
        &exe,
    )
    .expect("install v2 service definition");
    let service_name = installed.definition.service_name.clone();
    let service_version =
        crate::daemon::backend_handle_adoption::SOLDR_DAEMON_SERVICE_VERSION.to_string();

    let dead_session_socket = unique_test_socket_path(temp.path(), "d-dead-relay.session.sock");
    let broker_socket = unique_test_socket_path(temp.path(), "broker-dead-relay.sock");

    runtime.block_on(async {
        let handle =
            register_verified_test_backend(&service_name, &service_version, &dead_session_socket)
                .await;
        // Remove the socket path so the backend endpoint is definitively dead
        // while the registered route is still present in `state.registry`.
        let _ = std::fs::remove_file(&dead_session_socket);

        let state = test_broker_state_with_loader(service_dir);
        state
            .registry
            .lock()
            .unwrap()
            .insert(BrokerInstanceKey::Shared, handle);
        assert_eq!(state.registry.lock().unwrap().len(), 1);

        let listener = create_listener(&broker_socket).expect("bind broker test socket");
        let client_name =
            running_process::broker::server::singleton_bind::wrap_socket_name(&broker_socket)
                .expect("client name");
        let shutdown = Arc::new(crate::daemon::shutdown_signal::ShutdownSignal::default());

        let server_state = Arc::clone(&state);
        let server_shutdown = Arc::clone(&shutdown);
        let server = tokio::spawn(async move {
            let stream = listener.accept().await.expect("accept client");
            let peer = running_process::broker::server::connection::peer_identity_from_tokio_stream(
                &stream,
            )
            .expect("peer identity");
            handle_connection(stream, peer, server_state, server_shutdown, Instant::now()).await
        });

        let mut client = crate::platform::ipc::connect::connect_local_socket(client_name)
            .await
            .expect("connect broker");
        let (saw_negotiated, saw_handoff_fallback_ack) =
            send_hello_and_observe_fallback(&mut client, &service_name, &service_version).await;

        let server_result = server.await.expect("server join");
        assert!(saw_negotiated, "must negotiate the registered route first");
        assert!(
            !saw_handoff_fallback_ack,
            "broker must NOT send HandoffAck {{ accepted: false }} when pre-dial to dead backend fails"
        );
        assert!(
            server_result.is_err(),
            "broker handler should report the failed backend pre-dial"
        );
        assert!(
            state.registry.lock().unwrap().is_empty(),
            "stale dead backend route must be evicted from state.registry after pre-dial fails"
        );
    });
}

#[test]
fn control_tunnel_reply_accept_requires_connected_backend_stream() {
    let rejected = DaemonControlTunnelReply::reject("not running", true);
    assert!(!rejected.accepted);
    assert!(rejected.not_running);
    assert_eq!(rejected.error_detail, "not running");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let sock_str = unique_test_socket_path(dir.path(), "backend.sock");
        let listener = create_listener(&sock_str).expect("listener");
        let client_name =
            running_process::broker::server::singleton_bind::wrap_socket_name(&sock_str)
                .expect("name");
        let accept_task = tokio::spawn(async move { listener.accept().await });
        let stream = crate::platform::ipc::connect::connect_local_socket(client_name)
            .await
            .expect("connect");
        let _server = accept_task.await.expect("join").expect("accepted");
        let (reply, _connected) = DaemonControlTunnelReply::accept(ConnectedBackendStream(stream));
        assert!(reply.accepted);
        assert!(!reply.not_running);
        assert!(reply.error_detail.is_empty());
    });
}

/// soldr#5665: while a route is quarantined for graceful shutdown by the
/// reaper, `BrokerState::route()` must return a retryable `ErrorRateLimited`
/// refusal (never handing out the stopping backend) and
/// `private_control_endpoint_for_service()` must return `None`.
#[test]
fn quarantined_route_refuses_hello_as_retryable_and_hides_control_endpoint() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let service_dir = temp.path().join("services");
    std::fs::create_dir_all(&service_dir).expect("service dir");
    let service_name = "soldr-daemon-quarantine-test";
    let sock_a = unique_test_socket_path(temp.path(), "d-quar-a.session.sock");
    let sock_b = unique_test_socket_path(temp.path(), "d-quar-b.session.sock");

    runtime.block_on(async {
        let handle_a = register_verified_test_backend(service_name, "0.9.0", &sock_a).await;
        let handle_b = register_verified_test_backend("soldr-daemon-other", "0.9.0", &sock_b).await;

        let state = test_broker_state_with_loader(service_dir);
        {
            let mut reg = state.registry.lock().unwrap();
            reg.insert(BrokerInstanceKey::Shared, handle_a);
            reg.insert(BrokerInstanceKey::Shared, handle_b);
        }

        let start = Instant::now();
        {
            let mut owners = state.route_owners.lock();
            owners.record_request(
                service_name,
                crate::broker_reaper::RequesterKey::Identified(crate::broker_reaper::PidKey {
                    pid: 1,
                    start_token: 1,
                }),
                start,
            );
            let _ = owners.sweep(
                start + crate::broker_reaper::DEFAULT_GRACE,
                crate::broker_reaper::DEFAULT_GRACE,
                |_| false,
            );
            let claimed = owners.claim_reap(
                service_name,
                start + crate::broker_reaper::DEFAULT_GRACE,
                crate::broker_reaper::DEFAULT_GRACE,
            );
            assert!(claimed.is_some());
        }

        // Control endpoint lookup must hide the quarantined route while keeping
        // unrelated live routes reachable.
        assert!(
            state
                .private_control_endpoint_for_service(service_name)
                .is_none(),
            "quarantined route must not expose its stopping control endpoint"
        );
        assert!(
            state
                .private_control_endpoint_for_service("soldr-daemon-other")
                .is_some(),
            "unrelated live route must remain reachable during another route's quarantine"
        );

        // Hello routing for the quarantined route must return retryable
        // ErrorRateLimited, never Negotiated pointing at the stopping backend.
        let hello = Hello {
            client_min_protocol: ENVELOPE_VERSION as u32,
            client_max_protocol: ENVELOPE_VERSION as u32,
            service_name: service_name.into(),
            wanted_version: "0.9.0".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            request_id: "test-quarantine".into(),
            peer_pid: std::process::id(),
            client_lib_name: "soldr".into(),
            client_lib_version: env!("CARGO_PKG_VERSION").into(),
            peer_attestation_nonce: client_host_attestation(),
            ..Default::default()
        };
        let frame = Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Request as i32,
            payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
            payload: hello.encode_to_vec(),
            request_id: 88,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: String::new(),
            tracestate: String::new(),
        };
        let peer = running_process::broker::server::PeerIdentity {
            pid: std::process::id(),
            uid_or_sid: "test-user".into(),
        };
        let reply = state.route(frame, peer);
        assert!(
            retryable_route_refusal(&reply).is_some(),
            "quarantined route must produce retryable ErrorRateLimited refusal, got: {reply:?}"
        );
    });
}

/// A route registered for a copy of this test binary, so that the copy can be
/// replaced or deleted like an installed daemon (soldr#6053).
struct RegisteredRoute {
    state: Arc<BrokerState>,
    paths: crate::core::SoldrPaths,
    registered: std::path::PathBuf,
    service_name: String,
    image_hash: String,
}

const ROUTE_VERSION: &str = crate::daemon::backend_handle_adoption::SOLDR_DAEMON_SERVICE_VERSION;

fn registered_route(temp: &std::path::Path) -> RegisteredRoute {
    let registered = temp.join("installed").join("soldr-daemon");
    std::fs::create_dir_all(registered.parent().expect("parent")).expect("install dir");
    std::fs::copy(std::env::current_exe().expect("current_exe"), &registered).expect("copy image");
    let services = temp.join("services");
    let paths = crate::core::SoldrPaths::with_root(temp.join("soldr-root"));
    let installed = crate::daemon::service_definition::install_service_definition_to_dir_for_paths(
        &services,
        &paths,
        &registered,
    )
    .expect("install service definition");
    let image_hash = installed.definition.labels
        [crate::daemon::backend_handle_adoption::SOLDR_DAEMON_IMAGE_HASH_LABEL]
        .clone();
    RegisteredRoute {
        state: test_broker_state_with_loader(services),
        paths,
        registered,
        service_name: installed.definition.service_name,
        image_hash,
    }
}

impl RegisteredRoute {
    fn insert(&self, handle: running_process::broker::backend_handle::BackendHandle) {
        self.state
            .registry
            .lock()
            .unwrap()
            .insert(BrokerInstanceKey::Shared, handle);
    }

    /// The endpoint the broker hands out, or its refusal.
    fn ask(&self, wanted_version: &str) -> Result<String, String> {
        let hello = Hello {
            client_min_protocol: PROTOCOL_VERSION,
            client_max_protocol: PROTOCOL_VERSION,
            service_name: self.service_name.clone(),
            wanted_version: wanted_version.into(),
            peer_pid: std::process::id(),
            ..Default::default()
        };
        let frame = Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Request as i32,
            payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
            payload: hello.encode_to_vec(),
            ..Default::default()
        };
        let peer = running_process::broker::server::PeerIdentity {
            pid: std::process::id(),
            uid_or_sid: "test-user".into(),
        };
        match self.state.route(frame, peer).result.expect("reply result") {
            hello_reply::Result::Negotiated(negotiated) => Ok(negotiated.backend_pipe),
            hello_reply::Result::Refused(refused) => Err(refused.reason),
        }
    }
}

/// soldr#6053: an upgrade replaced the registered daemon file while its daemon
/// kept serving. Every request then re-verified the daemon, one at a time.
#[test]
fn a_burst_of_requests_for_a_live_daemon_does_not_queue_after_an_upgrade() {
    use running_process::broker::backend_handle::DaemonProcess;
    const REQUESTS: usize = 32;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let route = registered_route(temp.path());
    let socket = unique_test_socket_path(temp.path(), "d-burst.session.sock");

    // The claim and placed image let the launcher adopt the daemon too. The
    // placed file is not a program, so nothing here can start a real daemon.
    let handle = runtime.block_on(register_verified_test_backend(
        &route.service_name,
        ROUTE_VERSION,
        &socket,
    ));
    let daemon: DaemonProcess = handle.daemon_process.clone();
    let placed = temp.path().join("placed-image");
    std::fs::write(&placed, b"placed").expect("placed image");
    route
        .state
        .launcher
        .seed_placed_image(&route.service_name, &route.image_hash, &placed);
    let claim =
        crate::daemon::backend_handle_adoption::with_generation_key(&route.service_name, || {
            crate::daemon::backend_handle_adoption::broker_route_claim_path(&route.paths)
        });
    std::fs::create_dir_all(claim.parent().expect("claim dir")).expect("create claim dir");
    let mut encoded = Vec::new();
    daemon
        .encode_probe_identity(&mut encoded)
        .expect("encode claim");
    std::fs::write(&claim, encoded).expect("write claim");
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows {
        let _ = std::fs::remove_file(&socket);
    }
    runtime.spawn({
        let listener = {
            let _context = runtime.enter();
            create_listener(&socket).expect("bind daemon listener")
        };
        let mux = Arc::new(crate::daemon::session_endpoint::soldr_session_endpoint_mux(
            daemon,
        ));
        async move {
            while let Ok(stream) = listener.accept().await {
                let mux = Arc::clone(&mux);
                tokio::spawn(async move { answer_probe(stream, &mux).await });
            }
        }
    });
    route.insert(handle);
    std::fs::write(&route.registered, b"the next release").expect("upgrade in place");

    let barrier = std::sync::Barrier::new(REQUESTS);
    let replies: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..REQUESTS)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    route.ask(ROUTE_VERSION)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("request thread"))
            .collect()
    });
    let queued: Vec<_> = replies
        .iter()
        .filter_map(|reply| reply.as_ref().err())
        .collect();
    assert!(
        queued.is_empty(),
        "{} of {REQUESTS} requests were sent back to wait: {}",
        queued.len(),
        queued[0]
    );
    assert!(replies.iter().all(|reply| reply.as_ref() == Ok(&socket)));
}

#[test]
#[ignore = "child process for a_dead_or_replaced_daemon_is_never_handed_out"]
fn stand_in_daemon() {
    let _ = io::Read::read_to_end(&mut io::stdin(), &mut Vec::new());
}

/// soldr#6053: only the verified process with the route's image may be reused.
#[test]
fn a_dead_or_replaced_daemon_is_never_handed_out() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let route = registered_route(temp.path());
    // Without an image the launcher refuses, so only reuse can succeed.
    std::fs::remove_file(&route.registered).expect("remove registered image");
    let socket = |name: &str| unique_test_socket_path(temp.path(), name);
    let register = |socket: &str, pid: u32| {
        runtime.block_on(register_verified_test_process(
            &route.service_name,
            ROUTE_VERSION,
            socket,
            pid,
        ))
    };

    // A live daemon of this route, but with another image.
    let mut other_image = register(&socket("d-image.session.sock"), std::process::id());
    other_image.daemon_process.exe_hash = [0xAA; 32];
    route.insert(other_image);
    assert!(route.ask(ROUTE_VERSION).is_err(), "wrong image was reused");

    let mut child = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--ignored", "stand_in_daemon"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn stand-in daemon");
    let old = socket("d-old.session.sock");
    route.insert(register(&old, child.id()));
    assert_eq!(route.ask(ROUTE_VERSION), Ok(old));
    assert!(route.ask("0.0.1").is_err(), "wrong version was reused");

    child.kill().expect("kill stand-in daemon");
    child.wait().expect("reap stand-in daemon");
    assert!(route.ask(ROUTE_VERSION).is_err(), "dead daemon was reused");

    let new = socket("d-new.session.sock");
    route.insert(register(&new, std::process::id()));
    assert_eq!(route.ask(ROUTE_VERSION), Ok(new));
}
