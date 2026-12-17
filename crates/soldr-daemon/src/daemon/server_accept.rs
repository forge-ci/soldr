// Control-endpoint accept loops, split from `server_runtime.rs` for the
// soldr#2493 1,000-line production-source ceiling. `include!`d into
// `server.rs`, so it shares that module's imports.

/// What a control connection needs before the daemon's [`State`] exists
/// (soldr#3169).
///
/// The control endpoint is claimed at the start of bringup, for fencing, but
/// `State` -- the compile service and state store -- is ready seconds later.
/// The accept loop used to start only once `State` did, so a connection in
/// that window sat unserviced in the listen backlog: a target touch waited out
/// its 200 ms receipt-ack bound and reported "delivery is unconfirmed" for a
/// touch that was delivered moments later. Serving from the claim onwards, with
/// each request parked on this cell until `State` is published, acknowledges
/// receipt at once while everything that needs state still waits for it.
#[derive(Clone)]
struct ControlContext {
    daemon_identity: running_process::broker::backend_handle::DaemonProcess,
    shutdown: Arc<crate::daemon::maintenance::ShutdownSignal>,
    state: kernal_api::rt::tokio::sync::watch::Receiver<Option<Arc<State>>>,
    /// Permits for control requests being served; see
    /// [`MAX_CONTROL_REQUESTS_IN_FLIGHT`].
    in_flight: Arc<kernal_api::rt::tokio::sync::Semaphore>,
}

/// soldr#3839: a wedged daemon held 542 control sockets, one parked task per
/// client that gave up. Past this many requests in flight the daemon answers
/// with a loud error instead of parking another. Control requests are short,
/// so a healthy daemon never comes near it; resident-capacity leases are
/// long-lived by design and are not counted.
const MAX_CONTROL_REQUESTS_IN_FLIGHT: usize = 256;

impl ControlContext {
    fn new(
        daemon_identity: running_process::broker::backend_handle::DaemonProcess,
        shutdown: Arc<crate::daemon::maintenance::ShutdownSignal>,
        state: kernal_api::rt::tokio::sync::watch::Receiver<Option<Arc<State>>>,
    ) -> Self {
        Self {
            daemon_identity,
            shutdown,
            state,
            in_flight: Arc::new(kernal_api::rt::tokio::sync::Semaphore::new(
                MAX_CONTROL_REQUESTS_IN_FLIGHT,
            )),
        }
    }

    /// The daemon's state once bringup publishes it, or `None` when bringup
    /// failed and the publisher is gone.
    async fn state(&mut self) -> Option<Arc<State>> {
        self.state
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|state| (*state).clone())
    }
}

/// The control accept task, aborted when dropped: a bringup that returns early
/// must not leave an accept loop holding the endpoint it claimed.
struct AcceptTask(kernal_api::rt::tokio::task::JoinHandle<()>);

impl AcceptTask {
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AcceptTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Accept loop for the Unix control endpoint. `listener` is the claimed
/// filesystem socket from the platform listener leaf, which already
/// resolved each peer's identity and current-user admission during
/// accept.
// soldr#5149: request handlers still open SQLite per request; the daemon
// should own long-lived connections. Remove this allow when that lands.
#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_sqlite_open_in_loop))]
async fn run_accept_loop_unix(
    listener: crate::platform::ipc::listener::BoxedControlListener,
    control: ControlContext,
) -> std::io::Result<()> {
    loop {
        let accepted = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => continue,
        };
        if !accepted.peer.is_current_user {
            kernal_api::log::tracing::warn!(target: "soldr::daemon", "rejected foreign daemon-control peer");
            continue;
        }
        let peer = crate::daemon::ipc_peer::PeerIdentity::from_accepted_peer(&accepted.peer);
        let control = control.clone();
        kernal_api::rt::tokio::spawn(async move {
            let _ = handle_connection(accepted.stream, control, peer).await;
        });
    }
}

/// Claimed control endpoint ready to be handed to the accept loop.
enum ClaimedControlEndpoint {
    Unix(crate::platform::ipc::listener::BoxedControlListener),
    Windows {
        pipe_name: String,
        first: crate::platform::ipc::peer::PipeServer,
    },
}

/// Claim the private daemon control endpoint synchronously before publishing
/// the broker route claim.
///
/// Unix binds and tightens its filesystem socket; Windows creates the first
/// owner-only named-pipe instance (`first_pipe_instance = true`) so the pipe
/// already exists before any client dials after route publication and before
/// the rest of the pool creates non-first instances (soldr#4688).
fn claim_control_endpoint(paths: &SoldrPaths) -> std::io::Result<ClaimedControlEndpoint> {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let pipe_name = crate::daemon::session_endpoint::resolved_control_endpoint_path(paths)?
            .to_string_lossy()
            .into_owned();
        let first = crate::platform::ipc::peer::create_owner_only_windows_pipe(&pipe_name, true)?;
        Ok(ClaimedControlEndpoint::Windows { pipe_name, first })
    } else {
        let sock = crate::daemon::session_endpoint::resolved_control_endpoint_path(paths)?;
        let (listener, _identity) =
            crate::platform::ipc::listener::claim_control_endpoint_at(&sock)?;
        Ok(ClaimedControlEndpoint::Unix(listener))
    }
}

fn spawn_control_accept_loop(
    claimed: ClaimedControlEndpoint,
    control: ControlContext,
) -> kernal_api::rt::tokio::task::JoinHandle<()> {
    match claimed {
        ClaimedControlEndpoint::Unix(listener) => kernal_api::rt::tokio::spawn(async move {
            let _ = run_accept_loop_unix(listener, control).await;
        }),
        ClaimedControlEndpoint::Windows { pipe_name, first } => kernal_api::rt::tokio::spawn(async move {
            run_accept_loop_windows(pipe_name, first, control).await;
        }),
    }
}

/// Accept loop for the Windows control endpoint: a self-replenishing
/// named-pipe instance pool (see [`accept_windows_pipe_instance`]).
// soldr#5149: request handlers still open SQLite per request; the daemon
// should own long-lived connections. Remove this allow when that lands.
#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_sqlite_open_in_loop))]
async fn run_accept_loop_windows(
    pipe_name: String,
    first: crate::platform::ipc::peer::PipeServer,
    control: ControlContext,
) {
    let pool_size = windows_listener_pool_size();
    kernal_api::log::tracing::info!(
        pool_size,
        "soldr-daemon Windows named-pipe listener pool ready"
    );
    let first_pipe_name = pipe_name.clone();
    let first_control = control.clone();
    kernal_api::rt::tokio::spawn(async move {
        if let Err(error) =
            serve_windows_pipe_instance(first_pipe_name, first, first_control).await
        {
            kernal_api::log::tracing::debug!(%error, "Windows named-pipe listener exited");
        }
    });
    for _ in 1..pool_size {
        spawn_windows_pipe_instance(pipe_name.clone(), control.clone());
    }
    // Park until shutdown rather than forever. The pool instances are
    // detached and self-replenishing, so aborting this task cannot stop
    // them — each instance observes the same signal and drops its own pipe
    // handle. Returning here is what lets the caller's `.await` complete.
    control.shutdown.wait().await;
}

fn spawn_windows_pipe_instance(pipe_name: String, control: ControlContext) {
    // Keep this launcher synchronous. Calling `kernal_api::rt::tokio::spawn` directly from
    // `accept_windows_pipe_instance` would make the async function's opaque
    // future recursively depend on itself, which Windows rejects because its
    // `Send` bound cannot be inferred.
    kernal_api::rt::tokio::spawn(async move {
        if let Err(error) = accept_windows_pipe_instance(pipe_name, control).await {
            kernal_api::log::tracing::debug!(%error, "Windows named-pipe listener exited");
        }
    });
}

async fn accept_windows_pipe_instance(
    pipe_name: String,
    control: ControlContext,
) -> std::io::Result<()> {
    // Never open a fresh instance once teardown has begun; that would
    // re-arm the endpoint the shutdown path is trying to retire.
    if control.shutdown.is_requested() {
        return Ok(());
    }
    let server = crate::platform::ipc::peer::create_owner_only_windows_pipe(&pipe_name, false)?;
    serve_windows_pipe_instance(pipe_name, server, control).await
}

async fn serve_windows_pipe_instance(
    pipe_name: String,
    mut server: crate::platform::ipc::peer::PipeServer,
    control: ControlContext,
) -> std::io::Result<()> {
    if control.shutdown.is_requested() {
        return Ok(());
    }

    // Drop the instance as soon as shutdown starts. Otherwise a wrapper can
    // connect after the compile service has latched shut. Unix drops its
    // listener with the accept task; this gives Windows the same fallback.
    let connected = kernal_api::rt::tokio::select! {
        result = crate::platform::ipc::peer::pipe_server_connect(&mut server) => result.is_ok(),
        _ = control.shutdown.wait() => return Ok(()),
    };

    if control.shutdown.is_requested() {
        return Ok(());
    }
    if connected {
        // Replenish before parsing the connected request, keeping the pool
        // admission capacity independent from compile execution throughput.
        spawn_windows_pipe_instance(pipe_name, control.clone());
        let peer = PeerIdentity::from_windows_pipe_server(&mut server);
        let _ = handle_connection(server, control, peer).await;
    } else {
        spawn_windows_pipe_instance(pipe_name, control);
    }
    Ok(())
}
