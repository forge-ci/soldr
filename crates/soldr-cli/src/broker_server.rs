//! Soldr's single stable broker listener (#2476).
//!
//! Admin, readiness, Hello negotiation, route progress, and SESSION bytes all
//! share one accepted connection. After negotiation the broker attempts the
//! optimized handoff path; the portable baseline keeps that same connection
//! and transparently proxies it to the selected daemon endpoint.

use crate::broker_retry::effective_retry_after_ms;
use kernal_api::ipc::raw::local_socket::{tokio as local_socket, traits::tokio::Listener as _};
use kernal_api::rt::tokio;
use prost::Message;
use running_process::broker::protocol::{
    hello_reply, AdminRequest, AdminVerb, ErrorCode, Frame, FrameKind, Hello, HelloReply,
    PayloadEncoding, Refused, ADMIN_PAYLOAD_PROTOCOL, CONTROL_PAYLOAD_PROTOCOL, ENVELOPE_VERSION,
    MAX_FRAME_BYTES, PROTOCOL_VERSION,
};
use running_process::broker::server::{
    AdminSnapshot, BackendRegistry, BrokerInstanceKey, CombinedServiceDefinitionLoader,
    FdPressureGuard, HelloRouter, PeerCredentialPolicy, ServeHandoffContext, SpawnCoordinator,
};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::broker_deadlines::BrokerDeadlines;
use crate::broker_debug::broker_debug_enabled;
use crate::daemon::session_endpoint::{ControlEndpoint, SessionEndpoint};

pub(crate) fn broker_image_instance_id() -> io::Result<String> {
    let executable = std::env::current_exe()?;
    // soldr#2521 B1: machine-scoped memo so isolated roots share hits.
    let cache = crate::daemon::image_hash::machine_scoped_cache_dir(
        &crate::daemon::service_definition::broker_owned_paths()
            .cache
            .join("broker-image-hash"),
    );
    let digest = broker_image_digest(&cache, &executable)?;
    Ok(format_broker_instance_id(
        env!("CARGO_PKG_VERSION"),
        &digest,
    ))
}

fn broker_image_digest(
    cache: &std::path::Path,
    executable: &std::path::Path,
) -> io::Result<String> {
    if let Some(build_id) = crate::platform::executable::image::current_build_id() {
        // A linker build ID identifies the running image and is already mapped
        // into this process. Hash the short note to retain the existing 64-hex
        // instance-id shape without reading a 100+ MiB no-opt executable.
        // Hosts without one (and images linked without one) fall back below.
        return Ok(zccache::hash::hash_bytes(&build_id).to_hex().to_string());
    }
    crate::daemon::image_hash::cached_blake3_hex(cache, executable)
}

fn broker_server_instance_id() -> io::Result<String> {
    if let Some(instance_id) = crate::core::EnvKey::SoldrInternalBrokerInstanceId
        .var()
        .ok()
        .filter(|value| !value.is_empty())
    {
        return Ok(instance_id);
    }
    broker_image_instance_id()
}

fn format_broker_instance_id(version: &str, image_digest: &str) -> String {
    format!("soldr-{version}-{image_digest}")
}

/// Protobuf lane for route-start progress events (`RP` in ASCII).
pub(crate) const ROUTE_PROGRESS_PAYLOAD_PROTOCOL: u32 = 0x5250;
/// Soldr-private admin tunnel (`SC` in ASCII). The request selects an existing
/// verified daemon route; after a broker restart it may re-adopt a persisted
/// claim, but it never launches a missing backend.
pub(crate) const DAEMON_CONTROL_PAYLOAD_PROTOCOL: u32 = 0x5343;
const BROKER_LISTEN_BACKLOG: i32 = 1024;

#[derive(Clone, PartialEq, Message)]
pub(crate) struct RouteProgress {
    #[prost(string, tag = "1")]
    pub stage: String,
    #[prost(uint32, tag = "2")]
    pub attempt: u32,
    #[prost(uint64, tag = "3")]
    pub elapsed_ms: u64,
    #[prost(string, tag = "4")]
    pub latest_result: String,
    #[prost(uint64, tag = "5")]
    pub retry_after_ms: u64,
}

/// Encoded in `Hello.peer_attestation_nonce`. The field was reserved for a
/// challenge-response payload, so carrying a protobuf attestation is additive
/// and leaves the frozen Hello field numbering intact.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct ClientHostAttestation {
    #[prost(string, tag = "1")]
    pub machine_id: String,
    #[prost(string, tag = "2")]
    pub boot_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct DaemonControlTunnelRequest {
    #[prost(string, tag = "1")]
    pub service_name: String,
    #[prost(string, tag = "2")]
    pub machine_id: String,
    #[prost(string, tag = "3")]
    pub boot_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub(crate) struct DaemonControlTunnelReply {
    #[prost(bool, tag = "1")]
    pub accepted: bool,
    #[prost(string, tag = "2")]
    pub error_detail: String,
    #[prost(bool, tag = "3")]
    pub not_running: bool,
}

pub(crate) fn client_host_attestation() -> Vec<u8> {
    let identity = running_process::broker::host_identity::current();
    ClientHostAttestation {
        machine_id: identity.machine_id,
        boot_id: identity.boot_id,
    }
    .encode_to_vec()
}

fn route_progress_heartbeat_interval(progress_silence: Duration) -> Duration {
    (progress_silence / 3)
        .max(Duration::from_millis(1))
        .min(Duration::from_secs(1))
}

/// `registry`/`spawn_coordinator`: raw std mutexes, typed by running_process (soldr#3836).
struct BrokerState {
    instance_id: String,
    loader: CombinedServiceDefinitionLoader,
    // `Arc`-wrapped so the reaper's spawned task can hold its own clone.
    registry: Arc<Mutex<BackendRegistry>>,
    spawn_coordinator: Mutex<SpawnCoordinator>,
    launcher: crate::broker_launcher::SoldrBackendLauncher,
    started_at: Instant,
    connections_open: AtomicU64,
    fd_guard: FdPressureGuard,
    /// Which processes asked for each route, so a route whose requesters are
    /// all gone can be torn down (soldr#3054). Populated from kernel-supplied
    /// peer credentials, never from anything the caller declares.
    route_owners: Arc<crate::platform::sync::Mutex<crate::broker_reaper::RouteOwnership>>,
}

#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_raw_sync_primitive))]
impl BrokerState {
    /// No connection open and no route owned (soldr#3193).
    fn is_idle(&self) -> bool {
        self.connections_open.load(Ordering::Relaxed) == 0 && self.route_owners.lock().len() == 0
    }

    fn route(
        &self,
        frame: Frame,
        peer: running_process::broker::server::PeerIdentity,
    ) -> HelloReply {
        if let Ok(hello) = Hello::decode(frame.payload.as_slice()) {
            // soldr#5665: never hand a client a backend whose daemon is
            // currently draining graceful shutdown; retryable refusal lets
            // `handle_connection` wait cleanly with progress frames until the
            // stopping daemon exits and is pruned.
            if self.route_owners.lock().is_quarantined(&hello.service_name) {
                return refused(
                    ErrorCode::ErrorRateLimited,
                    format!(
                        "backend for route {} is draining graceful shutdown; retrying after exit",
                        hello.service_name
                    ),
                    100,
                );
            }
            prune_dead_or_zombie_route(&self.registry, &hello.service_name);
        }
        let router = HelloRouter::with_lifecycle_monitor(&self.loader, &self.registry)
            .with_spawn_coordinator(&self.spawn_coordinator)
            .with_backend_launcher(&self.launcher);
        router.handle_frame(frame, peer)
    }

    /// soldr#4902: the registry is a std mutex that route work and the reaper
    /// take; locking it on a tokio worker parks that worker for as long as the
    /// holder runs. Enough parked workers and the accept loop, the first
    /// progress frame and every other connection stall together, which the
    /// client reports as `first-response deadline ... [no progress received]`.
    /// Anything async that needs the registry goes through these.
    async fn snapshot_off_worker(self: &Arc<Self>) -> io::Result<AdminSnapshot> {
        let state = Arc::clone(self);
        tokio::task::spawn_blocking(move || state.snapshot())
            .await
            .map_err(|error| io::Error::other(format!("admin snapshot worker failed: {error}")))
    }

    async fn instance_for_route_off_worker(
        self: &Arc<Self>,
        service_name: &str,
        service_version: &str,
        backend_pipe: &str,
    ) -> io::Result<Option<BrokerInstanceKey>> {
        let state = Arc::clone(self);
        let (name, version, pipe) = (
            service_name.to_string(),
            service_version.to_string(),
            backend_pipe.to_string(),
        );
        tokio::task::spawn_blocking(move || state.instance_for_route(&name, &version, &pipe))
            .await
            .map_err(|error| io::Error::other(format!("route lookup worker failed: {error}")))
    }

    fn snapshot(&self) -> AdminSnapshot {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        AdminSnapshot::from_registry(
            &self.instance_id,
            self.started_at.elapsed(),
            true,
            self.connections_open.load(Ordering::Relaxed),
            &registry,
            &[],
        )
        .with_fd_pressure_demoted(self.fd_guard.is_demoted())
    }

    fn instance_for_route(
        &self,
        service_name: &str,
        service_version: &str,
        backend_pipe: &str,
    ) -> Option<BrokerInstanceKey> {
        let registry = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let instance = registry.iter().find_map(|(key, handle)| {
            (key.service_name == service_name
                && key.service_version == service_version
                && handle.daemon_process.ipc_endpoint.path == backend_pipe)
                .then(|| key.instance.clone())
        });
        instance
    }

    fn private_control_endpoint_for_service(&self, service_name: &str) -> Option<ControlEndpoint> {
        let debug = broker_debug_enabled();
        let started = Instant::now();
        // soldr#5665: do not dial or re-adopt a backend quarantined for
        // graceful shutdown; its accept loops are already aborted.
        if self.route_owners.lock().is_quarantined(service_name) {
            return None;
        }
        prune_dead_or_zombie_route(&self.registry, service_name);
        {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            registry.prune_stale();
            let endpoint = registry.iter().find_map(|(key, handle)| {
                (key.service_name == service_name).then(|| {
                    SessionEndpoint::from_host_wire(&handle.daemon_process.ipc_endpoint.path)
                        .control_endpoint()
                })
            });
            if let Some(endpoint) = endpoint {
                if debug {
                    eprintln!(
                        "soldr broker: control route {service_name} found in registry endpoint={}",
                        endpoint.logical()
                    );
                }
                return Some(endpoint);
            }
        }
        if debug {
            eprintln!("soldr broker: re-adopting control route {service_name}");
        }
        let adopted = match self
            .launcher
            .adopt_existing_control_route(&self.loader, service_name)
        {
            Ok(adopted) => adopted,
            Err(error) => {
                if debug {
                    eprintln!("soldr broker: control route {service_name} could not be re-adopted: {error}");
                }
                None
            }
        }?;
        let endpoint = SessionEndpoint::from_host_wire(&adopted.1.daemon_process.ipc_endpoint.path)
            .control_endpoint();
        if debug {
            eprintln!(
                "soldr broker: control route {service_name} re-adopted endpoint={} elapsed={:?}",
                endpoint.logical(),
                started.elapsed()
            );
        }
        if self.route_owners.lock().is_quarantined(service_name) {
            return None;
        }
        self.registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(adopted.0, adopted.1);
        Some(endpoint)
    }
}

#[cfg(test)]
use crate::daemon::session_endpoint::private_control_endpoint_from_session;

struct OpenConnection(Arc<BrokerState>);

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.connections_open.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_raw_sync_primitive))] // broker lifetime
pub(crate) fn serve(endpoint: &crate::broker_identity::ResolvedBrokerEndpoint) -> io::Result<()> {
    let endpoint = endpoint.clone();
    std::thread::Builder::new()
        .name("soldr-broker-main".into())
        .spawn(move || serve_on_runtime_thread(&endpoint))
        .map_err(|error| {
            io::Error::other(format!("could not spawn broker runtime thread: {error}"))
        })?
        .join()
        .map_err(|_| io::Error::other("broker runtime thread panicked"))?
}

#[cfg_attr(dylint_lib = "soldr_dylints", allow(ban_raw_sync_primitive))]
fn serve_on_runtime_thread(
    endpoint: &crate::broker_identity::ResolvedBrokerEndpoint,
) -> io::Result<()> {
    // soldr#2493 follow-up: every step between the caller's `binding stable
    // endpoint` line and the `stable endpoint bound at` line below is timed
    // and reported as it completes. A broker that stalls in cold start now
    // names the phase it stalled in instead of going silent.
    use crate::broker_bringup::phase;
    // Start the clock before the first phase, but open the durable log only
    // after the broker directory has been secured: the recorder's `open_append`
    // would otherwise create that directory itself, at the default umask.
    let bringup_started = Instant::now();

    endpoint
        .create_owner_only_directories()
        .map_err(io::Error::other)?;
    // soldr#4763: even when invoked manually (or from an older starter),
    // detach the long-lived broker from the caller's working directory.
    crate::platform::process::spawn::release_process_cwd(endpoint.executable_path.parent());
    if let Some(diagnostic) = endpoint.fallback_diagnostic() {
        eprintln!("soldr broker: {diagnostic}");
    }
    let mut bringup = crate::broker_bringup::BringupRecorder::resuming(
        bringup_started,
        endpoint.executable_path.parent(),
    );
    bringup.phase(phase::SECURE_DIRECTORIES);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("soldr-broker")
        .build()?;
    bringup.phase(phase::TOKIO_RUNTIME);
    let peer_policy = PeerCredentialPolicy::current_user()
        .ok_or_else(|| io::Error::other("current-user broker peer policy is unavailable"))?;
    bringup.phase(phase::PEER_POLICY);
    // Split out of the state construction below: this is the only phase that
    // can block on another process (the image-hash lock), so it must be
    // attributable on its own rather than folded into `broker_state`.
    let instance_id = broker_server_instance_id()?;
    bringup.phase(phase::INSTANCE_ID);
    let state = Arc::new(BrokerState {
        instance_id,
        loader: CombinedServiceDefinitionLoader::new(
            running_process::broker::server::service_definition_dir(),
        ),
        registry: Arc::new(Mutex::new(BackendRegistry::new())),
        spawn_coordinator: Mutex::new(SpawnCoordinator::new()),
        launcher: crate::broker_launcher::SoldrBackendLauncher::new(),
        started_at: Instant::now(),
        connections_open: AtomicU64::new(0),
        fd_guard: FdPressureGuard::default(),
        route_owners: Arc::new(crate::platform::sync::Mutex::new(
            crate::broker_reaper::RouteOwnership::new(),
        )),
    });
    bringup.phase(phase::BROKER_STATE);
    let runtime_context = runtime.enter();
    let listener = bind_listener(endpoint)?;
    drop(runtime_context);
    bringup.phase(phase::BIND_LISTENER);
    // soldr#5251: this broker now owns the endpoint; what an older one refused
    // no longer applies.
    crate::daemon::service_definition::forget_refused_daemon_env_keys(
        &running_process::broker::server::service_definition_dir(),
    );
    println!(
        "soldr broker: stable endpoint bound at {} (admin+hello+session)",
        endpoint.bind_endpoint
    );
    runtime.block_on(serve_loop(
        listener,
        state,
        Arc::new(peer_policy),
        endpoint.bind_endpoint.clone(),
        endpoint.executable_path.clone(),
    ))
}

async fn serve_loop(
    listener: local_socket::Listener,
    state: Arc<BrokerState>,
    peer_policy: Arc<PeerCredentialPolicy>,
    endpoint: String,
    executable: std::path::PathBuf,
) -> io::Result<()> {
    // soldr#3158: a broadcast, latching signal — not a bare `Notify`.
    // Three loops park on this one signal (this accept loop, the route
    // reaper, the RSS watchdog), and `Notify::notify_one()` wakes exactly
    // one of them. The reaper registers first, so it consumed every
    // cooperative SHUTDOWN and the accept loop below never broke: each
    // `soldr broker stop` burned its full drain deadline and force-killed
    // a broker that had accepted the request and simply never heard it.
    let shutdown = Arc::new(crate::daemon::shutdown_signal::ShutdownSignal::default());
    let claim = crate::broker_endpoint_owner::EndpointClaim::shared(&endpoint);
    let reaper = tokio::spawn(crate::broker_reaper::run_route_reaper(
        Arc::clone(&state.route_owners),
        Arc::clone(&state.registry),
        (Arc::clone(&shutdown), Arc::clone(&claim)),
    ));
    // soldr#3075: a broker whose install directory was deleted (a disposable
    // HOME) can never be reached again, so it stands itself down.
    let home_watch = tokio::spawn(crate::broker_image_watch::run_home_watch(
        Arc::clone(&shutdown),
        crate::broker_image_watch::BROKER_HOME_CHECK_INTERVAL,
        move || crate::broker_image_watch::install_directory_present(&executable),
    ));
    // soldr#3193: a broker nobody uses for the idle window stands down.
    let idle_state = Arc::clone(&state);
    let idle_standdown =
        crate::broker_idle::spawn_standdown(&shutdown, move || idle_state.is_idle());
    // soldr#3057: the broker watches its own RSS against the same
    // SOLDR_DAEMON_RSS_CEILING_BYTES ceiling the daemon uses, rather than
    // cross-checking a specific daemon's breach.
    //
    // A host audit alongside the daemon-side leak found 180 `soldr-broker`
    // processes independently holding 3.61 GiB -- the broker is a
    // long-lived process in its own right and can balloon with no daemon
    // ever breaching at all, so watching only "did my daemon breach" would
    // miss the finding that motivated this in the first place. Reacting to
    // a specific daemon's breach instead (or in addition) would need the
    // broker to map a `BackendRegistry` route back to that route's
    // `SoldrPaths` and poll its `rss-ceiling-v1.json` -- solvable, but it
    // would lean on exactly the Child-handle/zombie-reaping plumbing the
    // companion investigation (soldr#3057's second finding) found broken:
    // the broker never retains a waitable handle on a daemon it spawned
    // past `launch()` returning, so there is no clean "this daemon just
    // exited because of a breach" signal to hang a reaction off yet. Self-
    // monitoring needs none of that: it reuses this exact, already-tested
    // sample/dump/die primitive unmodified, with no new cross-process
    // plumbing. This is a real gap -- a broker serving several healthy
    // routes will not exit just because one of their daemons breaches --
    // and is left as follow-up once the broker-population/zombie-reaping
    // design question (not in scope here) is settled.
    let rss_ceiling_bytes = crate::daemon::rss_ceiling::ceiling_bytes_from_env();
    crate::daemon::rss_ceiling::start_sampled_profiler_if_configured(rss_ceiling_bytes);
    let rss_watchdog = rss_ceiling_bytes.map(|ceiling_bytes| {
        let watchdog_paths = crate::daemon::service_definition::broker_owned_paths();
        let watchdog_shutdown = Arc::clone(&shutdown);
        tokio::spawn(crate::daemon::rss_ceiling::run_watchdog(
            watchdog_paths,
            watchdog_shutdown,
            ceiling_bytes,
            crate::daemon::rss_ceiling::ProcessRole::Broker,
        ))
    });
    let mut connections = tokio::task::JoinSet::new();
    // A failed `accept()` pauses only the accept arm: shutdown and the
    // connection reaping below keep running.
    let mut accept_failures = crate::daemon::accept_retry::AcceptFailures::default();
    let mut accept_resumes_at: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            biased;
            () = shutdown.wait() => break,
            () = tokio::time::sleep_until(accept_resumes_at.unwrap_or_else(tokio::time::Instant::now)),
                if accept_resumes_at.is_some() => accept_resumes_at = None,
            accepted = listener.accept(), if accept_resumes_at.is_none() => {
                let stream = match accepted {
                    Ok(stream) => {
                        accept_failures.succeeded();
                        stream
                    }
                    Err(error) => match accept_failures.delay_after("broker", error) {
                        Ok(delay) => {
                            accept_resumes_at = Some(tokio::time::Instant::now() + delay);
                            continue;
                        }
                        // Not `?`: dropping the runtime can wait without limit
                        // on blocked connection threads.
                        Err(error) => crate::daemon::accept_retry::exit_without_listener(
                            "broker",
                            &error.to_string(),
                        ),
                    },
                };
                let peer = match running_process::broker::server::connection::peer_identity_from_tokio_stream(&stream) {
                    Ok(peer) => peer,
                    Err(error) => {
                        eprintln!("soldr broker: rejected peer without credentials: {error}");
                        continue;
                    }
                };
                if !peer_policy.allows(&peer) {
                    eprintln!("soldr broker: rejected foreign peer pid={}", peer.pid);
                    continue;
                }
                let accepted_at = Instant::now();
                state.connections_open.fetch_add(1, Ordering::Relaxed);
                let state = Arc::clone(&state);
                let shutdown = Arc::clone(&shutdown);
                connections.spawn(async move {
                    let _open = OpenConnection(Arc::clone(&state));
                    if let Err(error) = handle_connection(stream, peer, state, shutdown, accepted_at).await {
                        eprintln!("soldr broker: connection ended: {error}");
                    }
                });
            }
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    eprintln!("soldr broker: connection task failed: {error}");
                }
            }
        }
    }

    // Stop admission, then let already-negotiated same-connection proxies
    // drain. A bounded stop command may still terminate this process if a
    // client never closes.
    drop(listener);
    // The reaper watches for shutdown too, but abort rather than await it: it
    // may be mid-sleep, and a retiring broker must not wait out a sweep.
    reaper.abort();
    home_watch.abort();
    // Same reasoning as the reaper: a retiring broker must not wait out an
    // RSS_SAMPLE_INTERVAL sleep to finish shutting down.
    for handle in [rss_watchdog, idle_standdown].into_iter().flatten() {
        handle.abort();
    }
    claim.retire(); // soldr#3815: never a successor's socket
    while let Some(joined) = connections.join_next().await {
        if let Err(error) = joined {
            eprintln!("soldr broker: draining connection task failed: {error}");
        }
    }
    Ok(())
}

#[expect(clippy::cognitive_complexity, reason = "baseline, zackees/ci.yml#229")]
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn handle_connection(
    mut stream: local_socket::Stream,
    peer: running_process::broker::server::PeerIdentity,
    state: Arc<BrokerState>,
    shutdown: Arc<crate::daemon::shutdown_signal::ShutdownSignal>,
    accepted_at: Instant,
) -> io::Result<()> {
    let deadlines = BrokerDeadlines::from_env();
    let body = tokio::time::timeout(deadlines.first_response, read_frame_async(&mut stream))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "broker first frame deadline exceeded",
            )
        })??;
    let request = Frame::decode(body.as_slice())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    if request.payload_protocol == DAEMON_CONTROL_PAYLOAD_PROTOCOL {
        return handle_daemon_control_tunnel(stream, request, state).await;
    }

    if request.payload_protocol == ADMIN_PAYLOAD_PROTOCOL {
        let admin = AdminRequest::decode(request.payload.as_slice())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let snapshot = state.snapshot_off_worker().await?;
        let response =
            running_process::broker::server::admin::handle_admin_frame(request, &snapshot)
                .map_err(io::Error::other)?;
        write_frame_async(&mut stream, &response).await?;
        if AdminVerb::try_from(admin.verb) == Ok(AdminVerb::Shutdown) {
            request_shutdown(&shutdown);
        }
        return Ok(());
    }

    if request.payload_protocol != CONTROL_PAYLOAD_PROTOCOL {
        let reply = refused(
            ErrorCode::ErrorPeerRejected,
            "the first broker frame must be Hello or admin",
            0,
        );
        write_hello_reply(&mut stream, &request, &reply).await?;
        return Ok(());
    }
    if let Some(reply) = validate_client_host(&request) {
        write_hello_reply(&mut stream, &request, &reply).await?;
        return Ok(());
    }
    let hello = Hello::decode(request.payload.as_slice())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let route_started = Instant::now();
    let route_ceiling = tokio::time::Instant::now() + deadlines.route_ceiling;
    state.launcher.note_route_deadline(
        &hello.service_name,
        std::time::Instant::now() + deadlines.route_ceiling,
    );
    let mut observed_progress = state.launcher.subscribe_progress();
    let mut watch = crate::broker_deadlines::RouteWatch::new(&deadlines);
    let mut latest_route_result = "broker accepted the route request".to_string();
    let heartbeat_interval = route_progress_heartbeat_interval(deadlines.progress_silence);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + heartbeat_interval,
        heartbeat_interval,
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    write_progress(
        &mut stream,
        &request,
        RouteProgress {
            stage: "route-request".into(),
            attempt: 1,
            elapsed_ms: 0,
            latest_result: latest_route_result.clone(),
            retry_after_ms: 0,
        },
    )
    .await?;
    crate::broker_bringup::report_slow_first_progress(
        &hello.service_name,
        accepted_at.elapsed(),
        &state.connections_open,
    );
    // soldr#3054: record who asked, before the route is acquired rather than
    // after, so a caller that dies mid-acquisition still leaves the route
    // attributable and therefore reapable.
    crate::broker_reaper::record_route_request(&state.route_owners, &hello.service_name, peer.pid);

    let mut attempt = 0_u32;
    let reply = 'acquire: loop {
        attempt = attempt.saturating_add(1);
        let route_state = Arc::clone(&state);
        let route_frame = request.clone();
        let route_peer = peer.clone();
        let mut route =
            tokio::task::spawn_blocking(move || route_state.route(route_frame, route_peer));
        let reply = loop {
            tokio::select! {
                joined = &mut route => {
                    break joined.map_err(|error| io::Error::other(format!("route worker failed: {error}")))?;
                }
                progress = observed_progress.recv() => {
                    match progress {
                        Ok(progress) if progress.service_name == hello.service_name => {
                            watch.frame(&hello.service_name);
                            latest_route_result = progress.latest_result.clone();
                            write_progress(&mut stream, &request, RouteProgress {
                                stage: progress.stage.into(),
                                attempt,
                                elapsed_ms: route_started.elapsed().as_millis() as u64,
                                latest_result: progress.latest_result,
                                retry_after_ms: 0,
                            }).await?;
                        }
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err(io::Error::other("broker launcher progress channel closed"));
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    watch.frame(&hello.service_name);
                    write_progress(&mut stream, &request, RouteProgress {
                        stage: "route-wait".into(),
                        attempt,
                        elapsed_ms: route_started.elapsed().as_millis() as u64,
                        latest_result: latest_route_result.clone(),
                        retry_after_ms: 0,
                    }).await?;
                }
                _ = tokio::time::sleep_until(route_ceiling) => {
                    route.abort();
                    watch.ceiling_expired(&hello.service_name, attempt);
                    break 'acquire refused(
                        ErrorCode::ErrorBackendSpawnFailed,
                        format!(
                            "route acquisition exceeded its hard ceiling after {} attempts; latest result: {}",
                            attempt, latest_route_result
                        ),
                        0,
                    );
                }
            }
        };
        let Some((latest_result, retry_after_ms)) = retryable_route_refusal(&reply) else {
            break reply;
        };
        let delay = route_retry_delay(effective_retry_after_ms(&latest_result, retry_after_ms));
        latest_route_result = format!(
            "{latest_result}; {}",
            state.launcher.spawner_diagnostic(&hello.service_name)
        );
        write_progress(
            &mut stream,
            &request,
            RouteProgress {
                stage: "single-flight-wait".into(),
                attempt,
                elapsed_ms: route_started.elapsed().as_millis() as u64,
                latest_result: latest_route_result.clone(),
                retry_after_ms: delay.as_millis() as u64,
            },
        )
        .await?;
        let retry_deadline = tokio::time::Instant::now() + delay;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(retry_deadline) => break,
                _ = heartbeat.tick() => {
                    latest_route_result = format!(
                        "{latest_result}; {}",
                        state.launcher.spawner_diagnostic(&hello.service_name)
                    );
                    write_progress(&mut stream, &request, RouteProgress {
                        stage: "single-flight-wait".into(),
                        attempt,
                        elapsed_ms: route_started.elapsed().as_millis() as u64,
                        latest_result: latest_route_result.clone(),
                        retry_after_ms: retry_deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_millis() as u64,
                    }).await?;
                }
                _ = tokio::time::sleep_until(route_ceiling) => {
                    break 'acquire refused(
                        ErrorCode::ErrorBackendSpawnFailed,
                        format!(
                            "route acquisition exceeded its hard ceiling after {} attempts; latest result: {}",
                            attempt, latest_route_result
                        ),
                        0,
                    );
                }
            }
        }
    };
    write_hello_reply(&mut stream, &request, &reply).await?;
    let Some(hello_reply::Result::Negotiated(negotiated)) = reply.result.as_ref() else {
        return Ok(());
    };
    if negotiated.backend_pipe.is_empty() {
        return Err(io::Error::other("negotiated route has no daemon endpoint"));
    }

    if try_direct_handoff(&mut stream, &state, &hello.service_name, negotiated, &reply).await? {
        return Ok(());
    }

    relay_after_handoff_fallback(stream, &request, &state, &hello.service_name, negotiated).await
}

/// Latch the stop request and wake every loop parked on it (soldr#3158).
///
/// Both hazards are real here and pull in opposite directions, which is why
/// this goes through [`ShutdownSignal`] rather than a bare `Notify`: the
/// broker has several waiters, so `notify_one()` reaches only one of them,
/// while a handler that wins the scheduling race can signal before a loop
/// first polls, which `notify_waiters()` alone would drop. The latched flag
/// covers the second, broadcasting covers the first.
///
/// [`ShutdownSignal`]: crate::daemon::shutdown_signal::ShutdownSignal
fn request_shutdown(shutdown: &crate::daemon::shutdown_signal::ShutdownSignal) {
    shutdown.request();
}

async fn handle_daemon_control_tunnel(
    mut stream: local_socket::Stream,
    request_frame: Frame,
    state: Arc<BrokerState>,
) -> io::Result<()> {
    let request = DaemonControlTunnelRequest::decode(request_frame.payload.as_slice())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let local = running_process::broker::host_identity::current();
    let requested_service = request.service_name.clone();
    let existing_endpoint =
        if request.machine_id == local.machine_id && request.boot_id == local.boot_id {
            let lookup_state = Arc::clone(&state);
            tokio::task::spawn_blocking(move || {
                lookup_state.private_control_endpoint_for_service(&requested_service)
            })
            .await
            .map_err(|error| io::Error::other(format!("control adoption worker failed: {error}")))?
        } else {
            None
        };
    let decision = if request.machine_id != local.machine_id || request.boot_id != local.boot_id {
        ControlTunnelDecision::Rejected(DaemonControlTunnelReply::reject(
            "shared Soldr home points at a broker from another machine or boot; use a machine-local home",
            false,
        ))
    } else if let Some(endpoint) = existing_endpoint {
        dial_control_tunnel_backend(&state, &request.service_name, &endpoint.logical()).await
    } else {
        ControlTunnelDecision::Rejected(DaemonControlTunnelReply::reject(
            format!(
                "daemon route {} is not running in the broker registry",
                request.service_name
            ),
            true,
        ))
    };
    let (reply, backend) = decision.into_parts();
    write_frame_async(
        &mut stream,
        &Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Response as i32,
            payload_protocol: DAEMON_CONTROL_PAYLOAD_PROTOCOL,
            payload: reply.encode_to_vec(),
            request_id: request_frame.request_id,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: request_frame.traceparent,
            tracestate: request_frame.tracestate,
        },
    )
    .await?;
    let Some(backend) = backend else {
        return Ok(());
    };
    let mut backend = backend.into_inner();
    tokio::io::copy_bidirectional(&mut stream, &mut backend).await?;
    Ok(())
}

fn retryable_route_refusal(reply: &HelloReply) -> Option<(String, u64)> {
    let Some(hello_reply::Result::Refused(refused)) = reply.result.as_ref() else {
        return None;
    };
    (ErrorCode::try_from(refused.code) == Ok(ErrorCode::ErrorRateLimited)
        && refused.retry_after_ms > 0)
        .then(|| (refused.reason.clone(), refused.retry_after_ms))
}

fn route_retry_delay(retry_after_ms: u64) -> Duration {
    let ceiling = retry_after_ms.clamp(5, 1_000);
    let mut random = [0_u8; 8];
    let value = if kernal_api::random::SecureRandom::fill(&mut random).is_ok() {
        u64::from_le_bytes(random)
    } else {
        0
    };
    Duration::from_millis(5 + value % (ceiling - 4))
}

async fn write_handoff_fallback(
    stream: &mut local_socket::Stream,
    request: &Frame,
    negotiated: &running_process::broker::protocol::Negotiated,
) -> io::Result<()> {
    use running_process::broker::capabilities::CAP_HANDLE_PASSING;

    if negotiated.server_capabilities & CAP_HANDLE_PASSING == 0
        || negotiated.handle_passed_token.is_empty()
    {
        return Ok(());
    }
    let ack = running_process::broker::protocol::HandoffAck {
        token: negotiated.handle_passed_token.clone(),
        accepted: false,
        error_detail: "broker retained the accepted connection for proxy fallback".into(),
        correlation_id: negotiated.connection_id,
    };
    write_frame_async(
        stream,
        &Frame {
            envelope_version: PROTOCOL_VERSION,
            kind: FrameKind::Event as i32,
            payload_protocol: running_process::broker::protocol::HANDOFF_PAYLOAD_PROTOCOL,
            payload: ack.encode_to_vec(),
            request_id: request.request_id,
            payload_encoding: PayloadEncoding::None as i32,
            deadline_unix_ms: 0,
            traceparent: request.traceparent.clone(),
            tracestate: request.tracestate.clone(),
        },
    )
    .await
}

async fn try_direct_handoff(
    stream: &mut local_socket::Stream,
    state: &Arc<BrokerState>,
    service_name: &str,
    negotiated: &running_process::broker::protocol::Negotiated,
    reply: &HelloReply,
) -> io::Result<bool> {
    if !direct_handoff_eligible(
        negotiated.server_capabilities,
        &negotiated.handle_passed_token,
    ) {
        return Ok(false);
    }

    #[cfg(debug_assertions)]
    if crate::core::flag(crate::broker_debug::TEST_DISABLE_HANDOFF_ENV_VAR) {
        return Ok(false);
    }
    let Some(instance) = state
        .instance_for_route_off_worker(
            service_name,
            &negotiated.daemon_version,
            &negotiated.backend_pipe,
        )
        .await?
    else {
        return Ok(false);
    };
    let Ok(mut handoff_client) = duplicate_handoff_stream(stream) else {
        return Ok(false);
    };
    let state = Arc::clone(state);
    let service_name = service_name.to_string();
    let service_version = negotiated.daemon_version.clone();
    let handoff_endpoint = SessionEndpoint::from_host_wire(&negotiated.backend_pipe)
        .handoff_endpoint()
        .logical();
    let reply = reply.clone();
    let transferred = tokio::task::spawn_blocking(move || {
        let context = ServeHandoffContext {
            handoff_endpoint: &handoff_endpoint,
            service_name: &service_name,
            service_version: &service_version,
            instance: &instance,
            registry: &state.registry,
        };
        running_process::broker::server::try_transfer_negotiated_handoff(
            &context,
            &mut handoff_client,
            &reply,
        )
    })
    .await
    .map_err(|error| io::Error::other(format!("broker handoff worker failed: {error}")))?;
    if !transferred {
        return Ok(false);
    }
    let ack = running_process::broker::protocol::HandoffAck {
        token: negotiated.handle_passed_token.clone(),
        accepted: true,
        error_detail: String::new(),
        correlation_id: negotiated.connection_id,
    };
    write_handoff_ready_async(stream, &ack).await.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("backend accepted broker handoff but the ready event could not be delivered: {error}"),
        )
    })?;
    Ok(true)
}

fn direct_handoff_eligible(server_capabilities: u64, token: &[u8]) -> bool {
    use running_process::broker::capabilities::CAP_HANDLE_PASSING;

    // A duplicated Windows named-pipe handle can be converted and ACKed by
    // the daemon, yet the adopted SESSION receives ERROR_BROKEN_PIPE as soon
    // as the broker drops its original accepted handle. Keep Windows on the
    // same-connection relay, which preserves the protocol and ownership
    // contract without exposing a client-visible false-positive handoff.
    crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows
        && server_capabilities & CAP_HANDLE_PASSING != 0
        && !token.is_empty()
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

include!("broker_server_io.rs");
#[cfg(test)]
#[path = "broker_server_tests.rs"]
mod tests;
