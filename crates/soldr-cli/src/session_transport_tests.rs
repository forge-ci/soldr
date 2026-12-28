//! Unit tests for `session_transport`, split out to keep that file under the
//! 1,000-line production-source ceiling.

use super::setup::{compile_session_start, negotiate_with_proxy_retry};
use super::*;

#[test]
fn pre_output_error_is_attributed_without_output() {
    let err = SessionError::pre_output(io::Error::other("connect refused"));
    assert!(
        !err.output_started,
        "a setup failure must be identified as pre-output"
    );
}

#[test]
fn compile_session_uses_only_the_serialized_client_environment() {
    let start = compile_session_start(
        &["rustc".into(), "--version".into()],
        "/workspace".into(),
        vec![running_process::broker::protocol_v2::SessionEnvVar {
            key: "CLIENT_ONLY".into(),
            value: "present".into(),
        }],
    );

    assert!(start.clear_inherited_env);
    assert_eq!(
        start.environment_policy,
        running_process::broker::protocol_v2::EnvironmentPolicy::Clear as i32
    );
    assert_eq!(start.env.len(), 1);
    assert_eq!(start.env[0].key, "CLIENT_ONLY");
}

#[test]
fn busy_class_is_bounded_and_missing_endpoints_are_concrete() {
    assert!(broker_connect_is_busy(
        &io::Error::from_raw_os_error(231),
        Duration::from_millis(500)
    ));
    assert!(!broker_connect_is_busy(
        &io::Error::new(io::ErrorKind::NotFound, "absent"),
        Duration::ZERO
    ));
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        assert!(broker_connect_is_busy(
            &io::Error::from_raw_os_error(2),
            Duration::from_millis(1)
        ));
        assert!(!broker_connect_is_busy(
            &io::Error::from_raw_os_error(2),
            Duration::from_millis(51)
        ));
    }
}

#[test]
fn only_a_relay_lost_before_any_output_is_retried() {
    let lost_typed = |output_started| SessionError {
        output_started,
        broker_unreachable: false,
        source: io::Error::new(io::ErrorKind::UnexpectedEof, RelayClosedBeforeExit),
    };
    let lost = |output_started, kind, text: &str| SessionError {
        output_started,
        broker_unreachable: false,
        source: io::Error::new(kind, text.to_string()),
    };
    let eof = io::ErrorKind::UnexpectedEof;
    assert!(relay_lost_before_output(&lost_typed(false)));
    // An untyped UnexpectedEof without RelayClosedBeforeExit must not match by string alone.
    assert!(!relay_lost_before_output(&lost(
        false,
        eof,
        "SESSION relay closed before Exit"
    )));
    // soldr#4603: a broken pipe or reset before any output reaches this process
    // is the same pre-output daemon loss and is safe to retry once.
    assert!(relay_lost_before_output(&lost(
        false,
        io::ErrorKind::BrokenPipe,
        "Broken pipe (os error 32)"
    )));
    assert!(relay_lost_before_output(&lost(
        false,
        io::ErrorKind::ConnectionReset,
        "Connection reset by peer"
    )));
    // Output already reached the terminal: a retry would print it twice.
    assert!(!relay_lost_before_output(&lost_typed(true)));
    assert!(!relay_lost_before_output(&lost(
        true,
        io::ErrorKind::BrokenPipe,
        "Broken pipe (os error 32)"
    )));
    assert!(!relay_lost_before_output(&lost(
        true,
        io::ErrorKind::ConnectionReset,
        "Connection reset by peer"
    )));
    // A policy refusal or a timeout is not a lost relay.
    assert!(!relay_lost_before_output(&lost(
        false,
        io::ErrorKind::Other,
        "broker refused the daemon route"
    )));
    assert!(!relay_lost_before_output(&lost(
        false,
        io::ErrorKind::TimedOut,
        "broker first-response deadline exceeded"
    )));
    let mut unreachable = lost_typed(false);
    unreachable.broker_unreachable = true;
    assert!(!relay_lost_before_output(&unreachable));
}

#[test]
fn hello_retry_is_limited_to_pre_reply_disconnects() {
    assert!(broker_hello_retryable(&io::Error::other(
        BrokerClosedBeforeHelloReply
    )));
    // An untyped Other error with matching text must not match by string equality.
    assert!(!broker_hello_retryable(&io::Error::other(
        "broker closed before Hello reply"
    )));
    assert!(broker_hello_retryable(&io::Error::new(
        io::ErrorKind::ConnectionReset,
        "replaced broker"
    )));
    assert!(!broker_hello_retryable(&io::Error::other(
        "broker refused the daemon route"
    )));
    assert!(!broker_hello_retryable(&io::Error::new(
        io::ErrorKind::TimedOut,
        "route acquisition ceiling"
    )));
}

#[test]
fn relayed_diagnostic_suppresses_the_silent_fault_annotation() {
    assert!(mark_relayed_output(
        b"compiler terminated by a Unix signal\n"
    ));
    assert!(crate::exit_guard::spoke());
    assert!(!crate::exit_guard::needs_annotation(
        -1,
        crate::exit_guard::spoke()
    ));
}

#[test]
fn accepted_relay_that_never_negotiates_is_bounded() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (mut client, _server) = kernal_api::rt::tokio::io::duplex(64);
        let error = read_negotiated_with_deadlines(
            &mut client,
            1,
            crate::broker_deadlines::BrokerDeadlines {
                busy_budget: Duration::from_millis(10),
                first_response: Duration::from_millis(20),
                progress_silence: Duration::from_millis(20),
                route_ceiling: Duration::from_secs(1),
            },
        )
        .await
        .expect_err("a silent relay must not wait forever");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let text = error.to_string();
        assert!(text.contains("first-response deadline"), "{text}");
        assert!(text.contains("SOLDR_BROKER_FIRST_RESPONSE_MS"), "{text}");
    });
}

#[test]
fn continuous_progress_is_still_bounded_by_route_ceiling() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(4096);
        let writer = kernal_api::rt::tokio::spawn(async move {
            let mut elapsed_ms = 1_u64;
            loop {
                let progress = crate::broker_server::RouteProgress {
                    stage: "probe".into(),
                    attempt: 3,
                    elapsed_ms,
                    latest_result: "daemon still starting".into(),
                    retry_after_ms: 0,
                };
                let frame = Frame {
                    envelope_version: running_process::broker::protocol::PROTOCOL_VERSION,
                    kind: FrameKind::Event as i32,
                    payload_protocol: crate::broker_server::ROUTE_PROGRESS_PAYLOAD_PROTOCOL,
                    payload: progress.encode_to_vec(),
                    request_id: 2476,
                    payload_encoding: PayloadEncoding::None as i32,
                    deadline_unix_ms: 0,
                    traceparent: String::new(),
                    tracestate: String::new(),
                };
                let bytes = encode_framed(&frame).expect("encode progress");
                if server.write_all(&bytes).await.is_err() {
                    break;
                }
                elapsed_ms += 5;
                kernal_api::rt::tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let error = read_negotiated_with_deadlines(
            &mut client,
            2476,
            crate::broker_deadlines::BrokerDeadlines {
                busy_budget: Duration::from_millis(100),
                first_response: Duration::from_millis(200),
                // 40x the 5ms progress cadence: a contended runner's late
                // scheduler wake must never turn the expected *ceiling*
                // timeout into a *silence* timeout (four Windows-lane
                // failures on 2026-08-16 with the old 20ms budget).
                progress_silence: Duration::from_millis(200),
                route_ceiling: Duration::from_millis(400),
            },
        )
        .await
        .expect_err("progress must not defeat the absolute ceiling");
        writer.abort();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let text = error.to_string();
        assert!(text.contains("route acquisition ceiling"), "{text}");
        assert!(text.contains("request_id=2476"), "{text}");
        assert!(text.contains("stage=probe attempt=3"), "{text}");
        assert!(text.contains("daemon still starting"), "{text}");
    });
}

#[test]
fn compile_service_that_never_publishes_is_bounded() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (mut client, _server) = kernal_api::rt::tokio::io::duplex(64);
        let err = pump_session_output_with_timeout(
            &mut client,
            std::time::Duration::from_millis(20),
            &mut RelayProbe::disabled(),
        )
        .await
        .expect_err("a silent compile service must time out");
        assert_eq!(err.source.kind(), io::ErrorKind::TimedOut);
        assert!(!err.output_started);
    });
}

/// A broker that has accepted the connection but answers `delay` after the
/// Hello: the reply frame a busy-but-alive broker eventually sends.
async fn late_negotiated_reply(
    mut server: kernal_api::rt::tokio::io::DuplexStream,
    delay: Duration,
    handoff: bool,
) {
    use prost::Message as _;
    use running_process::broker::protocol::{
        hello_reply, Negotiated, PayloadEncoding, CONTROL_PAYLOAD_PROTOCOL,
    };
    kernal_api::rt::tokio::time::sleep(delay).await;
    let reply = HelloReply {
        result: Some(hello_reply::Result::Negotiated(Negotiated {
            backend_pipe: "late-pipe".to_string(),
            daemon_version: "9.9.9".to_string(),
            server_capabilities: if handoff {
                running_process::broker::capabilities::CAP_HANDLE_PASSING
            } else {
                0
            },
            handle_passed_token: if handoff { vec![1; 16] } else { Vec::new() },
            ..Default::default()
        })),
    };
    let frame = Frame {
        envelope_version: ENVELOPE_VERSION as u32,
        kind: FrameKind::Response as i32,
        payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
        payload: reply.encode_to_vec(),
        request_id: 1,
        payload_encoding: PayloadEncoding::None as i32,
        ..Default::default()
    };
    let bytes = encode_framed(&frame).expect("encode reply");
    server.write_all(&bytes).await.expect("write reply");
    server.flush().await.expect("flush reply");
    // Hold the stream open so EOF never races the client's read.
    kernal_api::rt::tokio::time::sleep(Duration::from_secs(60)).await;
}

/// soldr#3449: a broker that answers 3.4 s after the Hello -- what a loaded
/// 4-vCPU Windows runner produced -- completes under the default budgets. Time
/// is paused, so the wait costs nothing.
#[test]
fn a_busy_broker_answering_after_3_4_seconds_completes_under_the_defaults() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
        kernal_api::rt::tokio::spawn(late_negotiated_reply(
            server,
            Duration::from_millis(3400),
            false,
        ));
        let route = read_negotiated_with_deadlines(
            &mut client,
            1,
            crate::broker_deadlines::BrokerDeadlines::defaults(),
        )
        .await
        .expect("a busy broker must not be treated as dead");
        assert_eq!(route.backend_pipe, "late-pipe");
    });
}

/// The other half: a broker that never answers still fails, at the
/// first-response deadline, well inside the route ceiling.
#[test]
fn a_broker_that_never_answers_still_fails_at_the_first_response_deadline() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let deadlines = crate::broker_deadlines::BrokerDeadlines::defaults();
        let (mut client, _server) = kernal_api::rt::tokio::io::duplex(64);
        let started = kernal_api::rt::tokio::time::Instant::now();
        let error = read_negotiated_with_deadlines(&mut client, 1, deadlines)
            .await
            .expect_err("a silent broker must fail");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            error.to_string().contains("first-response deadline"),
            "{error}"
        );
        let waited = started.elapsed();
        assert!(waited >= deadlines.first_response, "{waited:?}");
        assert!(waited < deadlines.route_ceiling, "{waited:?}");
    });
}

async fn negotiate_test_reply(handoff: Option<bool>) -> Result<ReadyRoute, SessionError> {
    let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
    let _silent_broker = match handoff {
        Some(handoff) => {
            kernal_api::rt::tokio::spawn(late_negotiated_reply(server, Duration::ZERO, handoff));
            None
        }
        None => Some(server),
    };
    read_negotiated_with_deadlines(
        &mut client,
        1,
        crate::broker_deadlines::BrokerDeadlines::defaults(),
    )
    .await
    .map_err(SessionError::pre_output)
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
async fn only_handoff_timeout_retries_with_handle_passing_disabled() {
    let mut attempts = Vec::new();
    let deadline = kernal_api::rt::tokio::time::Instant::now() + Duration::from_secs(60);
    let route = negotiate_with_proxy_retry("test", deadline, |request_handoff| {
        attempts.push(request_handoff);
        negotiate_test_reply(Some(request_handoff))
    })
    .await
    .expect("the second negotiation succeeds without a handoff");
    assert_eq!(route.backend_pipe, "late-pipe");
    assert_eq!(attempts, [true, false]);

    attempts.clear();
    let result = negotiate_with_proxy_retry("test", deadline, |request_handoff| {
        attempts.push(request_handoff);
        negotiate_test_reply(None)
    })
    .await;
    assert_eq!(result.unwrap_err().source.kind(), io::ErrorKind::TimedOut);
    assert_eq!(attempts, [true]);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
async fn a_second_handoff_timeout_is_returned_without_another_attempt() {
    let mut attempts = Vec::new();
    let deadline = kernal_api::rt::tokio::time::Instant::now() + Duration::from_secs(60);
    let error = negotiate_with_proxy_retry("test", deadline, |request_handoff| {
        attempts.push(request_handoff);
        // A broker that offers handoff again still gets only two attempts.
        negotiate_test_reply(Some(true))
    })
    .await
    .expect_err("the second attempt also timed out");
    assert!(error
        .source
        .get_ref()
        .is_some_and(|cause| cause.is::<HandoffTimeout>()));
    assert_eq!(attempts, [true, false]);
}

#[test]
fn relay_probe_records_first_and_metadata_frames_only_when_enabled() {
    let mut off = RelayProbe::disabled();
    off.on_frame();
    off.on_output(br#"{"emit":"metadata"}"#);
    assert!(off.first_frame_ms.is_none() && off.metadata_frame_ms.is_none());

    let mut on = RelayProbe::disabled();
    on.enabled = true;
    on.on_frame();
    on.on_output(b"warning: unused\n");
    assert!(on.first_frame_ms.is_some());
    assert!(on.metadata_frame_ms.is_none());
    on.on_output(br#"{"artifact":"x.rmeta","emit":"metadata"}"#);
    let first = on.metadata_frame_ms;
    assert!(first.is_some());
    on.on_output(br#"{"emit":"metadata"}"#);
    assert_eq!(
        on.metadata_frame_ms, first,
        "only the first metadata frame counts"
    );
}

/// soldr#3815: a lost or unreachable daemon connection ends in a stand-alone
/// error naming the route, elapsed time, and recovery commands.
#[test]
fn connection_loss_is_a_loud_error_with_recovery_steps() {
    let err = SessionError::broker_unreachable(io::Error::new(
        io::ErrorKind::ConnectionRefused,
        "nothing listening",
    ));
    assert!(is_connection_failure(&err));
    let plain = connection_failure_message(&err, "soldr-daemon-x", Duration::from_secs(30), false);
    assert!(plain.contains("could not connect") && plain.contains("soldr-daemon-x"));
    assert!(plain.contains("30.0s") && plain.contains("soldr daemon status"));
    assert!(plain.contains("soldr daemon stop") && plain.contains("soldr logs paths"));
    assert!(!plain.contains('\x1b'));
    assert!(connection_failure_message(&err, "x", Duration::ZERO, true).starts_with("\x1b[1;31m"));
    let eof = SessionError {
        output_started: true,
        broker_unreachable: false,
        source: io::Error::new(io::ErrorKind::UnexpectedEof, RelayClosedBeforeExit),
    };
    assert!(connection_failure_message(&eof, "x", Duration::ZERO, false)
        .contains("lost the connection"));
}

/// A long compile on a live daemon is not a connection failure.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn stalled_compile_reply_times_out_without_reconnecting() {
    let (_relay, mut wrapper) = kernal_api::rt::tokio::io::duplex(128);
    let mut probe = RelayProbe::new(&[]);
    let err = pump_session_output_with_timeout(&mut wrapper, Duration::ZERO, &mut probe)
        .await
        .unwrap_err();

    assert_eq!(err.source.kind(), io::ErrorKind::TimedOut);
    assert!(err
        .source
        .to_string()
        .contains("SESSION compile reply did not complete"));
    assert!(err
        .source
        .to_string()
        .contains(crate::daemon::client::REPLY_TIMEOUT_ENV));
    assert!(!is_connection_failure(&err));
    assert!(!relay_lost_before_output(&err));
}

/// soldr#3815 follow-up: SESSION setup includes the broker launching the
/// daemon, so by default it gets the whole route ceiling -- a cold start on a
/// slow target-run host took longer than #3821's 30 s cap and failed. Only an
/// explicit positive SOLDR_CONNECT_DEADLINE_SECS tightens it.
#[test]
fn session_setup_defaults_to_the_route_ceiling() {
    let ceiling = Duration::from_secs(120);
    assert_eq!(session_setup_timeout(ceiling, None), ceiling);
    assert_eq!(session_setup_timeout(ceiling, Some("")), ceiling);
    assert_eq!(session_setup_timeout(ceiling, Some("0")), ceiling);
    assert_eq!(session_setup_timeout(ceiling, Some("nope")), ceiling);
    assert_eq!(
        session_setup_timeout(ceiling, Some("30")),
        Duration::from_secs(30)
    );
    assert_eq!(session_setup_timeout(ceiling, Some("600")), ceiling);
}

/// soldr#4217: once the broker's own `DEFAULT_HANDOFF_ACK_DEADLINE` (5 s)
/// expires, a loaded broker may deliver its fallback `HandoffAck` well past
/// 100 ms later. The client must wait `DEFAULT_HANDOFF_ACK_DEADLINE +
/// deadlines.progress_silence` so the compile still succeeds.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
async fn handoff_fallback_after_broker_ack_deadline_plus_100ms_succeeds() {
    use prost::Message as _;
    use running_process::broker::protocol::{
        hello_reply, Negotiated, PayloadEncoding, CONTROL_PAYLOAD_PROTOCOL,
        HANDOFF_PAYLOAD_PROTOCOL,
    };

    let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(4096);
    let token = vec![7u8; 16];
    let correlation_id = 42u64;
    let ack_delay =
        running_process::broker::server::DEFAULT_HANDOFF_ACK_DEADLINE + Duration::from_millis(500);
    kernal_api::rt::tokio::spawn(async move {
        let reply = HelloReply {
            result: Some(hello_reply::Result::Negotiated(Negotiated {
                backend_pipe: "fallback-pipe".to_string(),
                daemon_version: "9.9.9".to_string(),
                server_capabilities: running_process::broker::capabilities::CAP_HANDLE_PASSING,
                handle_passed_token: token.clone(),
                connection_id: correlation_id,
                ..Default::default()
            })),
        };
        let negotiated_frame = Frame {
            envelope_version: ENVELOPE_VERSION as u32,
            kind: FrameKind::Response as i32,
            payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
            payload: reply.encode_to_vec(),
            request_id: 1,
            payload_encoding: PayloadEncoding::None as i32,
            ..Default::default()
        };
        server
            .write_all(&encode_framed(&negotiated_frame).expect("encode negotiated"))
            .await
            .expect("write negotiated");
        server.flush().await.expect("flush negotiated");

        kernal_api::rt::tokio::time::sleep(ack_delay).await;

        let ack = HandoffAck {
            token,
            correlation_id,
            accepted: false,
            error_detail: String::new(),
        };
        let ack_frame = Frame {
            envelope_version: ENVELOPE_VERSION as u32,
            kind: FrameKind::Event as i32,
            payload_protocol: HANDOFF_PAYLOAD_PROTOCOL,
            payload: ack.encode_to_vec(),
            request_id: 1,
            payload_encoding: PayloadEncoding::None as i32,
            ..Default::default()
        };
        server
            .write_all(&encode_framed(&ack_frame).expect("encode ack"))
            .await
            .expect("write ack");
        server.flush().await.expect("flush ack");
        kernal_api::rt::tokio::time::sleep(Duration::from_secs(60)).await;
    });

    let route = read_negotiated_with_deadlines(
        &mut client,
        1,
        crate::broker_deadlines::BrokerDeadlines::defaults(),
    )
    .await
    .expect("fallback confirmation after 5.5 s must succeed under default progress_silence margin");
    assert_eq!(route.backend_pipe, "fallback-pipe");
}

/// soldr#4217: the handoff margin is governed by `BrokerDeadlines::progress_silence`,
/// so overriding `SOLDR_BROKER_PROGRESS_SILENCE_MS` tunes the handoff wait too.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
async fn handoff_deadline_honors_custom_progress_silence_budget() {
    let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
    kernal_api::rt::tokio::spawn(late_negotiated_reply(server, Duration::ZERO, true));
    let mut deadlines = crate::broker_deadlines::BrokerDeadlines::defaults();
    deadlines.progress_silence = Duration::from_millis(250);
    let started = kernal_api::rt::tokio::time::Instant::now();
    let error = read_negotiated_with_deadlines(&mut client, 1, deadlines)
        .await
        .expect_err("silent handoff must still time out");
    let waited = started.elapsed();
    let expected =
        running_process::broker::server::DEFAULT_HANDOFF_ACK_DEADLINE + deadlines.progress_silence;
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        error
            .get_ref()
            .is_some_and(|cause| cause.is::<HandoffTimeout>()),
        "{error}"
    );
    assert!(
        waited >= expected && waited < expected + Duration::from_millis(50),
        "expected timeout near {expected:?}, waited {waited:?}"
    );
}

/// soldr#4221: a version-skewed broker failure must explicitly name the skew,
/// mark itself as a control-plane failure (not a crate source error), and
/// direct the user to `soldr broker remove` rather than `soldr daemon stop`.
#[test]
fn skewed_broker_failure_names_broker_remove_and_control_plane() {
    let err = SessionError::pre_output(io::Error::new(
        io::ErrorKind::TimedOut,
        "broker first-response deadline exceeded",
    ));
    let ctx = failure::ConnectionFailureContext {
        broker_skew: Some(crate::broker_skew::BrokerSkew {
            running_broker: format!("soldr-0.9.54-{}", "a".repeat(64)),
            this_soldr: format!("soldr-0.9.65-{}", "b".repeat(64)),
            remedy: crate::broker_spawn::BROKER_REMOVE_COMMAND,
        }),
        recent_daemon_exit: None,
    };
    let text = failure::format_connection_failure(
        &err,
        "soldr-daemon-route",
        Duration::from_secs(10),
        false,
        &ctx,
    );
    assert!(text.contains("control-plane failure"), "{text}");
    assert!(text.contains("0.9.54-aaaaaaaa"), "{text}");
    assert!(text.contains("0.9.65-bbbbbbbb"), "{text}");
    assert!(text.contains("soldr broker remove"), "{text}");
    assert!(
        !text.contains("soldr daemon stop"),
        "skewed-broker recovery must not point at daemon stop: {text}"
    );
}

/// soldr#4222: when a daemon child recently aborted with a signal and left a
/// zccache watchdog diagnostic, the client connection-loss message surfaces
/// both the signal and the watchdog line.
#[test]
fn daemon_abort_signal_and_watchdog_cause_are_surfaced_on_disconnect() {
    let err = SessionError {
        output_started: false,
        broker_unreachable: false,
        source: io::Error::new(io::ErrorKind::BrokenPipe, "Broken pipe"),
    };
    let ctx = failure::ConnectionFailureContext {
        broker_skew: None,
        recent_daemon_exit: Some(crate::daemon_exit_attribution::DaemonExitSummary {
            pid: 9876,
            route: "soldr-daemon-route".into(),
            exit_code: None,
            signal: Some(6),
            signal_name: Some("SIGABRT".into()),
            summary: "signal SIGABRT (6)".into(),
            reason: Some("killed_by_signal".into()),
            sender_pid: Some(4321),
            in_flight_compiles: Some(2),
            hint: Some("check dmesg or journalctl -k".into()),
            watchdog_cause: Some("zccache: lock hold exceeded its budget.".into()),
            log_excerpt: Some("daemon error detail".into()),
            unix_ms: 1_000,
        }),
    };
    let text = failure::format_connection_failure(
        &err,
        "soldr-daemon-route",
        Duration::from_secs(2),
        false,
        &ctx,
    );
    assert!(text.contains("pid=9876"), "{text}");
    assert!(text.contains("SIGABRT"), "{text}");
    assert!(text.contains("killed_by_signal"), "{text}");
    assert!(text.contains("sent by pid=4321"), "{text}");
    assert!(text.contains("dmesg"), "{text}");
    assert!(text.contains("zccache: lock hold exceeded"), "{text}");
    assert!(text.contains("daemon error detail"), "{text}");
}

/// soldr#4902: a broker the kernel is throttling answers late. Under memory
/// pressure the client waits past the plain 10 s first-response deadline.
#[test]
fn a_silent_broker_under_cpu_pressure_gets_the_extended_first_response_deadline() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
        kernal_api::rt::tokio::spawn(late_negotiated_reply(
            server,
            Duration::from_secs(40),
            false,
        ));
        let probes = std::cell::Cell::new(0_u32);
        let route = read_negotiated_with_pressure(
            &mut client,
            1,
            crate::broker_deadlines::BrokerDeadlines::defaults(),
            || {},
            || {
                probes.set(probes.get() + 1);
                crate::broker_deadlines::PressureReading {
                    memory: None,
                    cpu: Some(soldr_platform::host::pressure::Pressure {
                        some: 41.0,
                        full: 6.0,
                    }),
                    io: None,
                    cpu_throttled: None,
                }
            },
        )
        .await
        .expect("a throttled broker must not be declared dead at 10 s");
        assert_eq!(route.backend_pipe, "late-pipe");
        assert_eq!(probes.get(), 1, "the extension is granted once");
    });
}

#[test]
fn pressure_never_extends_past_the_stretched_deadline_or_without_pressure() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let deadlines = crate::broker_deadlines::BrokerDeadlines::defaults();
        // Silent forever with pressure: fails at the 60 s stretch, not later.
        let (mut client, _server) = kernal_api::rt::tokio::io::duplex(64);
        let started = kernal_api::rt::tokio::time::Instant::now();
        let error = read_negotiated_with_pressure(
            &mut client,
            1,
            deadlines,
            || {},
            || crate::broker_deadlines::PressureReading {
                memory: Some(soldr_platform::host::pressure::Pressure {
                    some: 12.0,
                    full: 3.0,
                }),
                cpu: None,
                io: None,
                cpu_throttled: None,
            },
        )
        .await
        .expect_err("a silent broker must still fail");
        assert!(
            error.to_string().contains("first-response deadline"),
            "{error}"
        );
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        // Silent with no pressure reading: the plain 10 s deadline.
        let (mut client, _server) = kernal_api::rt::tokio::io::duplex(64);
        let started = kernal_api::rt::tokio::time::Instant::now();
        read_negotiated_with_pressure(&mut client, 1, deadlines, || {}, Default::default)
            .await
            .expect_err("a silent broker must fail");
        assert_eq!(started.elapsed(), deadlines.first_response);
    });
}

fn progress_bytes(request_id: u64, elapsed_ms: u64) -> Vec<u8> {
    let progress = crate::broker_server::RouteProgress {
        stage: "route-wait".into(),
        attempt: 1,
        elapsed_ms,
        latest_result: "broker accepted the route request".into(),
        retry_after_ms: 0,
    };
    encode_framed(&Frame {
        envelope_version: running_process::broker::protocol::PROTOCOL_VERSION,
        kind: FrameKind::Event as i32,
        payload_protocol: crate::broker_server::ROUTE_PROGRESS_PAYLOAD_PROTOCOL,
        payload: progress.encode_to_vec(),
        request_id,
        payload_encoding: PayloadEncoding::None as i32,
        ..Default::default()
    })
    .expect("encode progress")
}

/// A broker that sends one progress frame at once, then goes quiet for
/// `silence` (a runtime the kernel is throttling), then replies if `reply`.
async fn progress_then_silence(
    mut server: kernal_api::rt::tokio::io::DuplexStream,
    silence: Duration,
    reply: bool,
) {
    server
        .write_all(&progress_bytes(1, 0))
        .await
        .expect("write progress");
    kernal_api::rt::tokio::time::sleep(silence).await;
    if reply {
        late_negotiated_reply(server, Duration::ZERO, false).await;
    } else {
        kernal_api::rt::tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

fn paused_runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime")
}

/// soldr#4997: the first-response stretch also honours I/O pressure, which is
/// what jw22zc3 shows (I/O PSI full avg10 35-55 %) while memory and CPU PSI
/// sit below their thresholds.
#[test]
fn a_silent_broker_under_io_pressure_gets_the_extended_first_response_deadline() {
    paused_runtime().block_on(async {
        let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
        kernal_api::rt::tokio::spawn(late_negotiated_reply(
            server,
            Duration::from_secs(40),
            false,
        ));
        let route = read_negotiated_with_pressure(
            &mut client,
            1,
            crate::broker_deadlines::BrokerDeadlines::defaults(),
            || {},
            || crate::broker_deadlines::PressureReading {
                io: Some(soldr_platform::host::pressure::Pressure {
                    some: 60.0,
                    full: 40.0,
                }),
                ..Default::default()
            },
        )
        .await
        .expect("an I/O-stalled broker must not be declared dead at 10 s");
        assert_eq!(route.backend_pipe, "late-pipe");
    });
}

/// soldr#4997 (b): three of the four jw22zc3 failures were progress-silence
/// expiries after `broker accepted the route request`. A broker that already
/// proved itself alive (it sent progress) and then stalls gets one bounded
/// grace instead of failing at 5 s -- even when no pressure reading explains it.
#[test]
fn a_broker_that_stalls_after_progress_gets_the_bounded_silence_grace() {
    paused_runtime().block_on(async {
        for pressure in [
            crate::broker_deadlines::PressureReading::default(),
            crate::broker_deadlines::PressureReading {
                io: Some(soldr_platform::host::pressure::Pressure {
                    some: 60.0,
                    full: 40.0,
                }),
                ..Default::default()
            },
        ] {
            let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
            kernal_api::rt::tokio::spawn(progress_then_silence(
                server,
                Duration::from_secs(12),
                true,
            ));
            let marks = std::cell::Cell::new(0_u32);
            let route = read_negotiated_with_pressure(
                &mut client,
                1,
                crate::broker_deadlines::BrokerDeadlines::defaults(),
                || marks.set(marks.get() + 1),
                move || pressure,
            )
            .await
            .expect("a live broker stalled for 12 s must not fail the build");
            assert_eq!(route.backend_pipe, "late-pipe");
            assert_eq!(
                marks.get(),
                1,
                "the stall window restarts on each progress frame"
            );
        }
    });
}

/// The grace is bounded: true silence still fails, 30 s after the last frame.
#[test]
fn silence_after_progress_still_fails_at_the_bounded_grace() {
    paused_runtime().block_on(async {
        let (mut client, server) = kernal_api::rt::tokio::io::duplex(4096);
        kernal_api::rt::tokio::spawn(progress_then_silence(
            server,
            Duration::from_secs(600),
            false,
        ));
        let started = kernal_api::rt::tokio::time::Instant::now();
        let error = read_negotiated_with_pressure(
            &mut client,
            1,
            crate::broker_deadlines::BrokerDeadlines::defaults(),
            || {},
            Default::default,
        )
        .await
        .expect_err("a broker silent forever must fail");
        let text = error.to_string();
        assert!(text.contains("progress-silence deadline"), "{text}");
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    });
}

// soldr#5251: the route-only probe must drop a label an older broker refused,
// or every probe spends one of that broker's three spawn attempts.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_route_probe_redials_without_a_refused_label() {
    let mut label_sent = true;
    let dials = std::cell::Cell::new(0);
    let dropped = std::cell::Cell::new(false);
    let result = super::setup::redial_dropping_refused_env(
        || {
            dials.set(dials.get() + 1);
            label_sent = !dropped.get();
            let refused = label_sent;
            async move {
                if refused {
                    Err(io::Error::other("invalid daemon environment label"))
                } else {
                    Ok("routed")
                }
            }
        },
        |reason| {
            assert!(reason.contains("invalid daemon environment label"));
            !dropped.replace(true)
        },
    )
    .await;

    assert_eq!(result.expect("the second dial routes"), "routed");
    assert_eq!(dials.get(), 2);
    assert!(!label_sent);
}
