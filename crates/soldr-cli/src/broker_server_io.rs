async fn write_progress(
    stream: &mut kernal_api::ipc::raw::local_socket::tokio::Stream,
    request: &Frame,
    progress: RouteProgress,
) -> io::Result<()> {
    write_frame_async(
        stream,
        &Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Event as i32,
            payload_protocol: ROUTE_PROGRESS_PAYLOAD_PROTOCOL,
            payload: progress.encode_to_vec(),
            request_id: request.request_id,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: request.traceparent.clone(),
            tracestate: request.tracestate.clone(),
        },
    )
    .await
}

async fn write_hello_reply(
    stream: &mut kernal_api::ipc::raw::local_socket::tokio::Stream,
    request: &Frame,
    reply: &HelloReply,
) -> io::Result<()> {
    write_frame_async(
        stream,
        &Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Response as i32,
            payload_protocol: CONTROL_PAYLOAD_PROTOCOL,
            payload: reply.encode_to_vec(),
            request_id: request.request_id,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: request.traceparent.clone(),
            tracestate: request.tracestate.clone(),
        },
    )
    .await
}

async fn read_frame_async(
    stream: &mut kernal_api::ipc::raw::local_socket::tokio::Stream,
) -> io::Result<Vec<u8>> {
    use kernal_api::rt::tokio::io::AsyncReadExt as _;
    let mut header = [0_u8; 5];
    stream.read_exact(&mut header).await?;
    if header[0] != ENVELOPE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported broker framing version",
        ));
    }
    let len = u32::from_le_bytes(header[1..].try_into().expect("four bytes")) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "broker frame exceeds the maximum size",
        ));
    }
    let mut body = vec![0_u8; len];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

async fn write_frame_async(
    stream: &mut kernal_api::ipc::raw::local_socket::tokio::Stream,
    frame: &Frame,
) -> io::Result<()> {
    use kernal_api::rt::tokio::io::AsyncWriteExt as _;
    let body = frame.encode_to_vec();
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "broker frame exceeds u32"))?;
    let mut header = [0_u8; 5];
    header[0] = ENVELOPE_VERSION;
    header[1..].copy_from_slice(&len.to_le_bytes());
    stream.write_all(&header).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

fn bind_listener(
    endpoint: &crate::broker_identity::ResolvedBrokerEndpoint,
) -> io::Result<kernal_api::ipc::raw::local_socket::tokio::Listener> {
    create_listener(&endpoint.bind_endpoint)
}

fn create_listener(endpoint: &str) -> io::Result<kernal_api::ipc::raw::local_socket::tokio::Listener> {
    crate::platform::ipc::broker::bind_listener(endpoint, BROKER_LISTEN_BACKLOG)
}

const ZOMBIE_REAP_WAIT_BUDGET: Duration = Duration::from_millis(500);
const ZOMBIE_REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// If the registered backend for `service_name` is already dead or a Linux
/// zombie (`!inspect::is_alive(pid)`), wait briefly for `reap_on_exit_for_route`
/// to finish `waitpid` so `BackendRegistry::prune_stale` drops the dead entry
/// instead of returning a zombie route.
#[cfg_attr(dylint_lib = "soldr_dylints", expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception"))]
fn prune_dead_or_zombie_route(registry: &Mutex<BackendRegistry>, service_name: &str) {
    wait_for_dead_or_zombie_route_prune(
        || {
            let mut reg = registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reg.prune_stale();
            let dead_pid = reg.iter().find_map(|(key, handle)| {
                if key.service_name != service_name {
                    return None;
                }
                let pid = handle.daemon_process.pid;
                (!crate::platform::process::inspect::is_alive(pid)).then_some(pid)
            });
            dead_pid
        },
        ZOMBIE_REAP_WAIT_BUDGET,
        ZOMBIE_REAP_POLL_INTERVAL,
    );
}

fn wait_for_dead_or_zombie_route_prune(
    mut poll_dead_pid: impl FnMut() -> Option<u32>,
    budget: Duration,
    poll_interval: Duration,
) {
    let deadline = Instant::now() + budget;
    loop {
        if poll_dead_pid().is_none() || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(poll_interval);
    }
}

fn validate_client_host(request: &Frame) -> Option<HelloReply> {
    let hello = match Hello::decode(request.payload.as_slice()) {
        Ok(hello) => hello,
        Err(_) => {
            return Some(refused(
                ErrorCode::ErrorPeerRejected,
                "malformed broker Hello",
                0,
            ));
        }
    };
    if hello.peer_attestation_nonce.is_empty() {
        return Some(refused(
            ErrorCode::ErrorPeerRejected,
            "broker Hello omitted machine/boot attestation for the shared home",
            0,
        ));
    }
    let client = match ClientHostAttestation::decode(hello.peer_attestation_nonce.as_slice()) {
        Ok(attestation) => attestation,
        Err(_) => {
            return Some(refused(
                ErrorCode::ErrorPeerRejected,
                "soldr Hello carried a malformed machine/boot attestation",
                0,
            ));
        }
    };
    let local = running_process::broker::host_identity::current();
    if client.machine_id != local.machine_id || client.boot_id != local.boot_id {
        let mut reply = refused(
            ErrorCode::ErrorPeerRejected,
            "shared Soldr home points at a broker from another machine or boot; use a machine-local home",
            0,
        );
        if let Some(hello_reply::Result::Refused(ref mut detail)) = reply.result {
            detail
                .details
                .insert("client_machine_id".into(), client.machine_id);
            detail
                .details
                .insert("broker_machine_id".into(), local.machine_id);
            detail
                .details
                .insert("client_boot_id".into(), client.boot_id);
            detail
                .details
                .insert("broker_boot_id".into(), local.boot_id);
        }
        return Some(reply);
    }
    None
}

fn refused(code: ErrorCode, reason: impl Into<String>, retry_after_ms: u64) -> HelloReply {
    HelloReply {
        result: Some(hello_reply::Result::Refused(Refused {
            reason: reason.into(),
            daemon_min_protocol: PROTOCOL_VERSION,
            daemon_max_protocol: PROTOCOL_VERSION,
            code: code as i32,
            details: Default::default(),
            retry_after_ms,
        })),
    }
}

/// Bounded retry budget when pre-dialing a backend SESSION or private control
/// endpoint hits transient Windows `ERROR_PIPE_BUSY` backpressure (soldr#4988,
/// soldr#5008).
const BACKEND_DIAL_BUSY_BUDGET: Duration = Duration::from_secs(1);

fn backend_dial_is_transient_busy(error: &io::Error, elapsed: Duration) -> bool {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        // Windows briefly reports ERROR_FILE_NOT_FOUND (2) between one named-pipe
        // client disconnect and the server posting its next listener instance.
        if error.raw_os_error() == Some(2) {
            return elapsed < Duration::from_millis(50);
        }
        if matches!(
            error.raw_os_error(),
            Some(crate::platform::ipc::connect::ERROR_PIPE_BUSY) | Some(232) | Some(233)
        ) {
            return true;
        }
    }
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn endpoint_error_is_dead(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

async fn dial_backend_with_busy_retry(endpoint: &str) -> io::Result<local_socket::Stream> {
    dial_backend_with_busy_retry_budget(endpoint, BACKEND_DIAL_BUSY_BUDGET).await
}

async fn dial_backend_with_busy_retry_budget(
    endpoint: &str,
    budget: Duration,
) -> io::Result<local_socket::Stream> {
    let name = running_process::broker::server::singleton_bind::wrap_socket_name(endpoint)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let started = Instant::now();
    let mut attempt: u32 = 0;
    loop {
        match crate::platform::ipc::connect::connect_local_socket(name.clone()).await {
            Ok(stream) => return Ok(stream),
            Err(error)
                if backend_dial_is_transient_busy(&error, started.elapsed())
                    && started.elapsed() < budget =>
            {
                let delay = crate::platform::ipc::connect::busy_pipe_retry_delay(attempt);
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg_attr(dylint_lib = "soldr_dylints", expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception"))]
fn evict_unreachable_route(
    registry: &Mutex<BackendRegistry>,
    service_name: &str,
    backend_pipe: &str,
    endpoint_dead: bool,
) {
    prune_dead_or_zombie_route(registry, service_name);
    if !endpoint_dead {
        return;
    }
    let mut reg = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reg.prune_stale();
    // `BackendRegistry` in `running-process` only exposes `prune_stale()`,
    // which keeps entries whose PID has not finished exiting yet (for example
    // a draining daemon that already closed its listener or a route whose
    // socket path was unlinked). When the registry contains only this
    // unreachable route, clear it immediately so retries do not re-select the
    // dead endpoint.
    if !reg.is_empty()
        && reg.iter().all(|(key, handle)| {
            key.service_name == service_name
                && handle.daemon_process.ipc_endpoint.path == backend_pipe
        })
    {
        *reg = BackendRegistry::new();
    }
}

#[cfg_attr(dylint_lib = "soldr_dylints", expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception"))]
fn prune_dead_control_route(registry: &Mutex<BackendRegistry>, service_name: &str) -> bool {
    prune_dead_or_zombie_route(registry, service_name);
    let mut reg = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reg.prune_stale();
    let still_registered = reg.iter().any(|(key, _)| key.service_name == service_name);
    still_registered
}

async fn evict_unreachable_route_off_worker(
    state: &Arc<BrokerState>,
    service_name: &str,
    backend_pipe: &str,
    endpoint_dead: bool,
) {
    let registry = Arc::clone(&state.registry);
    let service_name = service_name.to_string();
    let backend_pipe = backend_pipe.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        evict_unreachable_route(&registry, &service_name, &backend_pipe, endpoint_dead);
    })
    .await;
}

async fn prune_dead_control_route_off_worker(
    state: &Arc<BrokerState>,
    service_name: &str,
) -> bool {
    let registry = Arc::clone(&state.registry);
    let service_name = service_name.to_string();
    tokio::task::spawn_blocking(move || prune_dead_control_route(&registry, &service_name))
        .await
        .unwrap_or(true)
}

/// soldr#5008: dial the backend SESSION endpoint BEFORE emitting
/// `HandoffAck { accepted: false }`. If the backend cannot be dialed, evict
/// the stale route and close without claiming proxy fallback is active so the
/// client's pre-session handshake retries cleanly instead of hitting
/// `Broken pipe (os error 32)` on `SessionStart`.
async fn relay_after_handoff_fallback(
    mut stream: local_socket::Stream,
    request: &Frame,
    state: &Arc<BrokerState>,
    service_name: &str,
    negotiated: &running_process::broker::protocol::Negotiated,
) -> io::Result<()> {
    let backend = match dial_backend_with_busy_retry(&negotiated.backend_pipe).await {
        Ok(backend) => backend,
        Err(error) => {
            eprintln!(
                "soldr broker: relay pre-dial to {} for {} failed before handoff fallback: {error}",
                negotiated.backend_pipe, service_name
            );
            evict_unreachable_route_off_worker(
                state,
                service_name,
                &negotiated.backend_pipe,
                endpoint_error_is_dead(&error),
            )
            .await;
            return Err(error);
        }
    };

    write_handoff_fallback(&mut stream, request, negotiated).await?;

    // Portable fallback: no reconnect. The exact accepted stream that carried
    // Hello now carries SessionStart and the complete compile exchange.
    crate::platform::ipc::relay::relay(stream, &[], backend).await
}

/// Connected daemon backend stream proof token (soldr#4988 / soldr#5136).
///
/// Only constructed after `dial_backend_with_busy_retry` succeeds; required by
/// [`DaemonControlTunnelReply::accept`] so an `accepted: true` control tunnel
/// reply without a connected backend stream is unrepresentable.
pub(crate) struct ConnectedBackendStream(local_socket::Stream);

impl ConnectedBackendStream {
    pub(crate) fn into_inner(self) -> local_socket::Stream {
        self.0
    }
}

impl DaemonControlTunnelReply {
    /// Construct an accepted reply paired with the already-connected backend stream.
    #[must_use]
    pub(crate) fn accept(backend: ConnectedBackendStream) -> (Self, ConnectedBackendStream) {
        (
            Self {
                accepted: true,
                error_detail: String::new(),
                not_running: false,
            },
            backend,
        )
    }

    /// Construct a rejected reply (never carries a backend stream).
    #[must_use]
    pub(crate) fn reject(error_detail: impl Into<String>, not_running: bool) -> Self {
        Self {
            accepted: false,
            error_detail: error_detail.into(),
            not_running,
        }
    }
}

enum ControlTunnelDecision {
    Accepted {
        reply: DaemonControlTunnelReply,
        backend: ConnectedBackendStream,
    },
    Rejected(DaemonControlTunnelReply),
}

impl ControlTunnelDecision {
    fn into_parts(self) -> (DaemonControlTunnelReply, Option<ConnectedBackendStream>) {
        match self {
            Self::Accepted { reply, backend } => (reply, Some(backend)),
            Self::Rejected(reply) => (reply, None),
        }
    }
}

/// soldr#4988: connect to the daemon's private control endpoint (with bounded
/// Windows `ERROR_PIPE_BUSY` retry) BEFORE writing `DaemonControlTunnelReply`.
async fn dial_control_tunnel_backend(
    state: &Arc<BrokerState>,
    service_name: &str,
    endpoint: &str,
) -> ControlTunnelDecision {
    match dial_backend_with_busy_retry(endpoint).await {
        Ok(backend) => {
            let (reply, backend) = DaemonControlTunnelReply::accept(ConnectedBackendStream(backend));
            ControlTunnelDecision::Accepted { reply, backend }
        }
        Err(error) => {
            eprintln!(
                "soldr broker: control tunnel pre-dial to {endpoint} for {service_name} failed: {error}"
            );
            let still_registered = prune_dead_control_route_off_worker(state, service_name).await;
            ControlTunnelDecision::Rejected(DaemonControlTunnelReply::reject(
                format!(
                    "daemon control endpoint {endpoint} for {service_name} could not be dialed: {error}"
                ),
                !still_registered,
            ))
        }
    }
}

/// The broker's accept arm. A failed `accept()` pauses only this future:
/// shutdown and connection reaping keep running beside it in `select!`.
#[derive(Default)]
struct AcceptGate {
    failures: crate::daemon::accept_retry::AcceptFailures,
    resumes_at: Option<tokio::time::Instant>,
}

impl AcceptGate {
    /// Cancel safe: the pause is kept in `self`, so a dropped call resumes it.
    async fn accept(&mut self, listener: &local_socket::Listener) -> local_socket::Stream {
        loop {
            if let Some(resumes_at) = self.resumes_at {
                tokio::time::sleep_until(resumes_at).await;
                self.resumes_at = None;
            }
            let error = match listener.accept().await {
                Ok(stream) => {
                    self.failures.succeeded();
                    return stream;
                }
                Err(error) => error,
            };
            match self.failures.delay_after("broker", error) {
                Ok(delay) => self.resumes_at = Some(tokio::time::Instant::now() + delay),
                // Not an `Err` return: dropping the runtime can wait without
                // limit on blocked connection threads.
                Err(error) => crate::daemon::accept_retry::exit_without_listener(
                    "broker",
                    &error.to_string(),
                ),
            }
        }
    }
}

async fn write_handoff_ready_async(
    stream: &mut local_socket::Stream,
    ack: &running_process::broker::protocol::HandoffAck,
) -> io::Result<()> {
    let frame = running_process::broker::server::handoff_ready_frame(ack);
    write_frame_async(stream, &frame).await
}

fn duplicate_handoff_stream(
    stream: &local_socket::Stream,
) -> io::Result<kernal_api::ipc::raw::local_socket::Stream> {
    crate::platform::ipc::broker::duplicate_stream(stream)
}
