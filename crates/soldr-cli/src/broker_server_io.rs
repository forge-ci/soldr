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
#[cfg_attr(dylint_lib = "ban_raw_sync_primitive", allow(ban_raw_sync_primitive))]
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
