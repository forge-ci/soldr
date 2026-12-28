/// Monotonic per-daemon compile counter. The id is stable within one
/// daemon process and meaningless across restarts — exactly the scope
/// the `SOLDR_DAEMON_TRACE` JSONL is designed for.
pub(crate) fn next_compile_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering as AOrdering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, AOrdering::Relaxed);
    format!("c{n:08x}")
}

/// Best-effort resolver for the `~/.soldr/cache/cook/<sha256>.tar.zst`
/// path. Returns the canonical content-addressed file even when the
/// file does not yet exist on disk — the path is informational only;
/// the `Response::CookHit` consumer is responsible for verifying
/// the sha256 of the bytes it reads.
fn cook_artifact_path(paths: &SoldrPaths, sha256: &[u8; 32]) -> PathBuf {
    paths
        .cache
        .join("cook")
        .join(format!("{}.tar.zst", hex_lower(sha256)))
}

fn hex_lower(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

/// Snapshot of daemon work that must keep the idle watchdog alive
/// (soldr#3377, soldr#5647).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DaemonActivitySnapshot {
    inflight_compiles: usize,
    maintenance_active: bool,
    active_resident_leases: usize,
    active_build_lease: bool,
}

impl DaemonActivitySnapshot {
    fn is_busy(self) -> bool {
        self.inflight_compiles > 0
            || self.maintenance_active
            || self.active_resident_leases > 0
            || self.active_build_lease
    }
}

/// Is the daemon idle enough to exit? Compiles, maintenance, active
/// resident-capacity leases (soldr#2878), and OS-held front-door build leases
/// are all activity (soldr#3377, soldr#5647): SESSION compiles and long
/// zero-compile stages like Nextest execution never touch the control-request
/// clock, so without this a build running past the idle timeout lost its
/// daemon mid-flight.
fn idle_exit_due(
    idle_for: Duration,
    idle_timeout: Duration,
    activity: DaemonActivitySnapshot,
) -> bool {
    !activity.is_busy() && idle_for >= idle_timeout
}

/// Non-destructive check for whether any front-door build currently holds
/// `BuildRootLease` (or is queued waiting on it).
///
/// Opens `build-leases/root-maintenance.lock` without creating directories or
/// files so polling never resurrects a deleted throwaway root or perturbs
/// `last_lease_change` mtime. Because `BuildRootLease` is an OS-held flock, a
/// crashed client releases it immediately on process exit.
fn has_active_build_lease(paths: &SoldrPaths) -> bool {
    if crate::cache_lib::build_active::any_waiting(paths) {
        return true;
    }
    let lock_path = paths
        .root
        .join("build-leases")
        .join("root-maintenance.lock");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => return true,
        Err(_) => return false,
    };
    match kernal_api::fs_try_lock_exclusive(&file) {
        Ok(()) => {
            let _ = kernal_api::fs_unlock(&file);
            false
        }
        Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => true,
        Err(_) => false,
    }
}

/// RAII counter for clients queued for or holding a resident-capacity lease
/// (`Request::AcquireResidentCapacity`, soldr#5647). Drops automatically on
/// explicit release, transport disconnect, or panic.
struct ActiveResidentLeaseGuard {
    active: Arc<AtomicUsize>,
}

impl ActiveResidentLeaseGuard {
    fn enter(active: &Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::AcqRel);
        Self {
            active: Arc::clone(active),
        }
    }
}

impl Drop for ActiveResidentLeaseGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

struct IdleWatchdogContext {
    paths: SoldrPaths,
    start_instant: Instant,
    last_activity_ms: Arc<AtomicU64>,
    exit_via_idle: Arc<AtomicBool>,
    shutdown: Arc<crate::daemon::maintenance::ShutdownSignal>,
    maintenance_activity: crate::daemon::maintenance::MaintenanceActivity,
    active_resident_leases: Arc<AtomicUsize>,
    inflight_count: fn() -> usize,
}

impl IdleWatchdogContext {
    fn touch_activity(&self) {
        let elapsed_ms = self.start_instant.elapsed().as_millis() as u64;
        self.last_activity_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        let now_ms = self.start_instant.elapsed().as_millis() as u64;
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

async fn run_idle_watchdog(state: Arc<State>, idle_timeout: Duration) {
    run_idle_watchdog_with_interval(
        state.idle_watchdog_context(),
        idle_timeout,
        IDLE_POLL_INTERVAL,
    )
    .await;
}

async fn run_idle_watchdog_with_interval(
    ctx: IdleWatchdogContext,
    idle_timeout: Duration,
    poll_interval: Duration,
) {
    let mut missing_image = crate::daemon::lifecycle::MissingImageDetector::default();
    loop {
        kernal_api::rt::tokio::time::sleep(poll_interval).await;
        let inflight = (ctx.inflight_count)();
        let maintenance_active = ctx.maintenance_activity.is_active();
        let active_resident_leases = ctx.active_resident_leases.load(Ordering::Acquire);
        let fast_busy = inflight > 0 || maintenance_active || active_resident_leases > 0;
        let active_build_lease = if fast_busy {
            false
        } else {
            let probe_paths = ctx.paths.clone();
            kernal_api::rt::tokio::task::spawn_blocking(move || {
                has_active_build_lease(&probe_paths)
            })
            .await
            .unwrap_or(false)
        };
        let activity = DaemonActivitySnapshot {
            inflight_compiles: inflight,
            maintenance_active,
            active_resident_leases,
            active_build_lease,
        };
        if activity.is_busy() {
            // Restart the idle clock: the timeout counts from the last
            // compile, maintenance, resident lease, or front-door build, not
            // from the last control request (soldr#3377, soldr#5647).
            ctx.touch_activity();
            missing_image.observe(Some(true));
            continue;
        }
        let idle_due = idle_exit_due(ctx.idle_for(), idle_timeout, activity);
        let superseded = !idle_due
            && own_image_superseded(
                &mut missing_image,
                crate::daemon::lifecycle::daemon_image_present(),
            );
        if idle_due || superseded {
            // Tag the exit reason BEFORE notifying so the main task's
            // post-shutdown lifecycle JSONL emit picks `died-idle`.
            ctx.exit_via_idle.store(true, Ordering::Relaxed);
            let cause = if superseded {
                crate::daemon::lifecycle::ShutdownCause::MissingImage
            } else {
                crate::daemon::lifecycle::ShutdownCause::IdleTimeout
            };
            ctx.shutdown.request_with_cause(cause);
            return;
        }
    }
}

/// Has this daemon's own executable been persistently absent? (soldr#4335, soldr#4603)
///
/// Gate and fixture roots are removed wholesale when their run ends, so an
/// idle daemon whose image is genuinely gone should stand down before the
/// 15-minute maintenance detector fires. Require `DAEMON_IMAGE_MISSING_STRIKES`
/// consecutive idle ticks (`MissingImageDetector`) rather than exiting on a
/// single transient `false` sighting.
fn own_image_superseded(
    detector: &mut crate::daemon::lifecycle::MissingImageDetector,
    present: Option<bool>,
) -> bool {
    detector.observe(present)
}

/// Exit as soon as the process that asked for this daemon is gone.
///
/// Separate from the idle watchdog on purpose: an owned daemon may be busy
/// right up to the moment its owner dies, so idleness is the wrong signal.
/// It shares `IDLE_POLL_INTERVAL` because both are coarse liveness polls and
/// a second cadence would only add a knob.
async fn run_owner_watchdog(state: Arc<State>, owner_pid: u32) {
    loop {
        kernal_api::rt::tokio::time::sleep(IDLE_POLL_INTERVAL).await;
        if state.shutdown.is_requested() {
            return;
        }
        if super::server::owner_has_exited(Some(owner_pid)) {
            // Tagged as an idle exit so the lifecycle JSONL records a chosen
            // shutdown rather than a crash. The two are the same class of
            // event: the daemon decided it had no further reason to run.
            state.exit_via_idle.store(true, Ordering::Relaxed);
            state
                .shutdown
                .request_with_cause(crate::daemon::lifecycle::ShutdownCause::OwnerExited {
                    owner_pid,
                });
            return;
        }
    }
}

/// Used by the `soldr daemon` CLI to derive sockets and paths in one
/// place. Mirrors [`crate::daemon::client::default_sock_path`].
pub fn server_sock_path(paths: &SoldrPaths) -> PathBuf {
    crate::daemon::client::default_sock_path(paths)
}

/// Wait (bounded) for in-flight compiles and active resident-capacity leases,
/// then record any compiles that will be cut (soldr#3377, soldr#5665).
async fn drain_inflight_activity(
    paths: &SoldrPaths,
    active_resident_leases: &AtomicUsize,
    reason: &str,
) {
    let _ = drain_inflight_activity_with(
        paths,
        crate::daemon::inflight_compiles::count,
        || active_resident_leases.load(Ordering::Acquire),
        SHUTDOWN_COMPILE_DRAIN,
        Duration::from_millis(100),
        reason,
    )
    .await;
}

async fn drain_inflight_activity_with(
    paths: &SoldrPaths,
    inflight_compiles: impl Fn() -> usize,
    active_resident_leases: impl Fn() -> usize,
    budget: Duration,
    poll_interval: Duration,
    reason: &str,
) -> bool {
    let deadline = std::time::Instant::now() + budget;
    let waiting_compiles = inflight_compiles();
    let waiting_leases = active_resident_leases();
    if waiting_compiles > 0 || waiting_leases > 0 {
        eprintln!(
            "soldr-daemon: {reason}: waiting up to {}s for {waiting_compiles} in-flight \
             compile(s) and {waiting_leases} active resident-capacity lease(s)",
            budget.as_secs()
        );
    }
    while (inflight_compiles() > 0 || active_resident_leases() > 0)
        && std::time::Instant::now() < deadline
    {
        kernal_api::rt::tokio::time::sleep(poll_interval).await;
    }
    record_compiles_cut(paths, reason);
    let remaining_leases = active_resident_leases();
    if remaining_leases > 0 {
        eprintln!(
            "soldr-daemon: {reason}: cutting {remaining_leases} active resident-capacity \
             lease(s) after {}s drain budget (soldr#5665)",
            budget.as_secs()
        );
    }
    inflight_compiles() == 0 && remaining_leases == 0
}

#[cfg(test)]
mod idle_watchdog_tests {
    use super::*;

    #[test]
    fn a_daemon_with_compiles_in_flight_is_never_idle() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot {
                inflight_compiles: 1,
                ..DaemonActivitySnapshot::default()
            }
        ));
        assert!(!idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot {
                inflight_compiles: 16,
                ..DaemonActivitySnapshot::default()
            }
        ));
    }

    #[test]
    fn maintenance_keeps_native_idle_watchdog_alive() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot {
                maintenance_active: true,
                ..DaemonActivitySnapshot::default()
            }
        ));
        assert!(idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot::default()
        ));
    }

    #[test]
    fn resident_and_build_leases_prevent_idle_exit() {
        let timeout = Duration::from_secs(600);
        assert!(!idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot {
                active_resident_leases: 1,
                ..DaemonActivitySnapshot::default()
            }
        ));
        assert!(!idle_exit_due(
            timeout * 10,
            timeout,
            DaemonActivitySnapshot {
                active_build_lease: true,
                ..DaemonActivitySnapshot::default()
            }
        ));
    }

    #[test]
    fn an_idle_daemon_exits_only_after_the_timeout() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(
            timeout - Duration::from_secs(1),
            timeout,
            DaemonActivitySnapshot::default()
        ));
        assert!(idle_exit_due(
            timeout,
            timeout,
            DaemonActivitySnapshot::default()
        ));
    }

    #[test]
    fn missing_image_exit_requires_consecutive_strikes() {
        let mut detector = crate::daemon::lifecycle::MissingImageDetector::default();
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        // A transient sighting clears the strike count.
        assert!(!own_image_superseded(&mut detector, Some(true)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(own_image_superseded(&mut detector, Some(false)));
    }

    fn test_watchdog_context(
        paths: SoldrPaths,
    ) -> (
        IdleWatchdogContext,
        Arc<crate::daemon::maintenance::ShutdownSignal>,
        Arc<AtomicUsize>,
    ) {
        let shutdown = Arc::new(crate::daemon::maintenance::ShutdownSignal::default());
        let active_resident_leases = Arc::new(AtomicUsize::new(0));
        let ctx = IdleWatchdogContext {
            paths,
            start_instant: Instant::now(),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
            exit_via_idle: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::clone(&shutdown),
            maintenance_activity: Default::default(),
            active_resident_leases: Arc::clone(&active_resident_leases),
            inflight_count: || 0,
        };
        (ctx, shutdown, active_resident_leases)
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_capacity_lease_prevents_idle_shutdown_until_released() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let (ctx, shutdown, active_resident_leases) = test_watchdog_context(paths);
        let lease_guard = ActiveResidentLeaseGuard::enter(&active_resident_leases);
        let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(1024);
        let lease_task = kernal_api::rt::tokio::spawn(async move {
            serve_resident_capacity_lease(&mut server, 1, lease_guard).await
        });

        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("acquired response"),
            Response::ResidentCapacityAcquired { permits: 1 }
        ));

        let watchdog = kernal_api::rt::tokio::spawn(run_idle_watchdog_with_interval(
            ctx,
            Duration::from_millis(50),
            Duration::from_millis(10),
        ));

        // Hold the resident-capacity lease past 3x the idle timeout.
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            !shutdown.is_requested(),
            "daemon must not idle-exit while a resident-capacity lease is held (soldr#5647)"
        );

        // Release the lease explicitly; the daemon must stay alive for the
        // ack and then become eligible for idle shutdown.
        crate::daemon::ipc::write_frame_async(&mut client, &Request::ReleaseResidentCapacity)
            .await
            .expect("release request");
        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("release ack"),
            Response::Ack
        ));
        assert!(lease_task.await.expect("lease task").expect("serve lease"));
        assert_eq!(active_resident_leases.load(Ordering::Acquire), 0);

        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), watchdog)
            .await
            .expect("watchdog should idle-exit once resident lease is released")
            .expect("watchdog task");
        assert!(shutdown.is_requested());
        assert!(matches!(
            shutdown.cause(),
            Some(crate::daemon::lifecycle::ShutdownCause::IdleTimeout)
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn build_activity_lease_prevents_idle_shutdown_until_dropped() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let build_lease =
            crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 5647)
                .expect("acquire build lease");
        let (ctx, shutdown, _) = test_watchdog_context(paths);

        let watchdog = kernal_api::rt::tokio::spawn(run_idle_watchdog_with_interval(
            ctx,
            Duration::from_millis(50),
            Duration::from_millis(10),
        ));

        // Hold the OS-level BuildActivityLease past 3x the idle timeout.
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(
            !shutdown.is_requested(),
            "daemon must not idle-exit while a BuildActivityLease is held (soldr#5647)"
        );

        drop(build_lease);

        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), watchdog)
            .await
            .expect("watchdog should idle-exit once BuildActivityLease is dropped")
            .expect("watchdog task");
        assert!(shutdown.is_requested());
        assert!(matches!(
            shutdown.cause(),
            Some(crate::daemon::lifecycle::ShutdownCause::IdleTimeout)
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_capacity_lease_disconnect_restores_idle_shutdown_eligibility() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let (ctx, shutdown, active_resident_leases) = test_watchdog_context(paths);
        let lease_guard = ActiveResidentLeaseGuard::enter(&active_resident_leases);
        let (mut client, mut server) = kernal_api::rt::tokio::io::duplex(1024);
        let lease_task = kernal_api::rt::tokio::spawn(async move {
            serve_resident_capacity_lease(&mut server, 1, lease_guard).await
        });

        assert!(matches!(
            crate::daemon::ipc::read_frame_async::<_, Response>(&mut client)
                .await
                .expect("acquired response"),
            Response::ResidentCapacityAcquired { permits: 1 }
        ));

        let watchdog = kernal_api::rt::tokio::spawn(run_idle_watchdog_with_interval(
            ctx,
            Duration::from_millis(50),
            Duration::from_millis(10),
        ));

        kernal_api::rt::tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!shutdown.is_requested());

        // Simulate client crash / abrupt disconnect without ReleaseResidentCapacity.
        drop(client);
        assert!(lease_task.await.expect("lease task").is_err());
        assert_eq!(active_resident_leases.load(Ordering::Acquire), 0);

        kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), watchdog)
            .await
            .expect("watchdog should idle-exit after client disconnect releases guard")
            .expect("watchdog task");
        assert!(shutdown.is_requested());
        assert!(matches!(
            shutdown.cause(),
            Some(crate::daemon::lifecycle::ShutdownCause::IdleTimeout)
        ));
    }

    #[test]
    fn has_active_build_lease_does_not_recreate_missing_root() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
        let missing_root = temp.path().join("deleted-throwaway-root");
        let paths = SoldrPaths::with_root(missing_root.clone());
        assert!(!has_active_build_lease(&paths));
        assert!(
            !missing_root.exists(),
            "probing for build leases must never recreate a removed root"
        );
    }
}
