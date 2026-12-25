//! Daemon-owned, exact-root cache maintenance (#1762–#1764).

use crate::cache_lib::gc::{self, GcOptions};
use crate::cache_lib::state_store::{BuildsDomain, DbPath};
use crate::cache_lib::target_registry::TargetRegistry;
use crate::core::SoldrPaths;
#[cfg(test)]
use crate::daemon::db;
use crate::daemon::history_gc;
use kernal_api::log::tracing;

/// The shared cooperative shutdown primitive, re-exported at its original
/// path (soldr#3158 moved it to `daemon::shutdown_signal` when the broker
/// began sharing it).
pub use crate::daemon::shutdown_signal::ShutdownSignal;
use crate::zccache_embedded::{
    EmbeddedDiskMaintenanceReport, EmbeddedDiskPolicy, SoldrZccacheService,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(test)]
use std::time::UNIX_EPOCH;
use std::time::{Duration, SystemTime};

mod activity;
mod build_safe_gc;
mod eager_prune;
mod persistence;
mod retired_status;
mod state_db_purge;
mod toolchain_backfill;
pub use activity::MaintenanceActivity;
use persistence::{
    atomic_write, filesystem_space, maintenance_dir, persist_status, read_last_full,
    read_last_full_attempt, record_last_full, record_last_full_attempt, store_marker_dir,
    unix_millis,
};
#[cfg(test)]
use persistence::{carry_forward_zccache_measurement, full_attempt_marker_path, full_marker_path};

pub const PRESSURE_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub const FULL_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
// soldr#3079: the shared soldr-owned staleness gate, not a copy of it.
const PRESSURE_STALE_AGE: Duration = crate::cache_lib::gc_policy::STALENESS_GATE;
const FULL_STALE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const STATUS_SCHEMA_VERSION: u32 = 2;
const FULL_MARKER: &str = "last-full-v1";
const FULL_ATTEMPT_MARKER: &str = "last-full-attempt-v1";
/// How often a pass deferred by an active build still maintains the embedded
/// store (soldr#3251). Each store pass scans the whole store, so it is throttled
/// unless the store is already over its budget.
const STORE_PASS_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Consecutive build-deferred full passes after which a deferred full pass
/// still runs its lease-free, build-safe work (soldr#3329). A deferred full
/// pass is retried every pressure tick, so ~12 pressure ticks = 1h.
const FULL_STARVATION_DEFERRALS: u32 = 12;

#[derive(Clone)]
pub struct MaintenanceContext {
    pub paths: SoldrPaths,
    pub db_path: DbPath<BuildsDomain>,
    pub compile_service: Arc<SoldrZccacheService>,
    pub shutdown: Arc<ShutdownSignal>,
    pub activity: MaintenanceActivity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceKind {
    Pressure,
    Full,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentOutcome {
    pub items_removed: u64,
    pub bytes_reclaimed: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceStatus {
    pub schema_version: u32,
    pub owning_root: String,
    pub daemon_identity: String,
    pub embedded_cache_root: String,
    pub disk_policy: EmbeddedDiskPolicy,
    pub attempted_at_ms: i64,
    pub successful_at_ms: Option<i64>,
    pub last_full_at_ms: Option<i64>,
    pub kind: MaintenanceKind,
    pub deferred_reason: Option<String>,
    pub filesystem_capacity_bytes: Option<u64>,
    pub filesystem_free_bytes: Option<u64>,
    pub filesystem_free_percent: Option<f64>,
    pub zccache: Option<EmbeddedDiskMaintenanceReport>,
    pub zccache_error: Option<String>,
    /// When [`Self::zccache`] was measured. A deferred pass never reaches the
    /// store, so it carries the last measured report forward with its original
    /// time rather than blanking it (soldr#3077). Absent in files written
    /// before this field existed.
    #[serde(default)]
    pub zccache_measured_at_ms: Option<i64>,
    pub cook: ComponentOutcome,
    pub history: ComponentOutcome,
    pub pep517_targets: ComponentOutcome,
    pub pep517_wheels: ComponentOutcome,
    pub trash: ComponentOutcome,
    pub workspace_targets: ComponentOutcome,
    pub daemon_events: ComponentOutcome,
    /// Verdict store (`<root>/verdicts/`) GC outcome (soldr#4703).
    #[serde(default)]
    pub verdicts: ComponentOutcome,
    pub legacy_zccache: ComponentOutcome,
    /// Toolchain store dedupe backfill and unreferenced-object GC (soldr#4518).
    /// Absent in status files written before this field existed.
    #[serde(default)]
    pub toolchain_store: ComponentOutcome,
    /// Shared Dylint library store (`<root>/dylint/libraries/`) GC outcome (soldr#4746).
    #[serde(default)]
    pub dylint_libraries: ComponentOutcome,
    /// Non-PEP517 `<root>/cargo-target/*` GC outcome (soldr#4746).
    #[serde(default)]
    pub cargo_targets: ComponentOutcome,
    /// Retired `<root>/v<X.Y.Z>` version directory GC outcome (soldr#4746).
    #[serde(default)]
    pub retired_versions: ComponentOutcome,
    /// Eager keep-latest pruning of idle Cargo `target/` directories (soldr#3809).
    /// Absent in status files written before this field existed.
    #[serde(default)]
    pub eager_prune: ComponentOutcome,
    /// Bytes held by retired embedded zccache version stores, measured before
    /// this pass swept them (soldr#3329). Retired stores sit beside the live
    /// store, so `zccache.usage_before_bytes` alone understates the footprint.
    #[serde(default)]
    pub retired_store_bytes: Option<u64>,
    #[serde(default)]
    pub retired_store_count: Option<u64>,
    /// Full passes deferred by an active build in a row (soldr#3329).
    #[serde(default)]
    pub consecutive_full_deferrals: u32,
}

impl MaintenanceStatus {
    fn new(context: &MaintenanceContext, kind: MaintenanceKind, now: SystemTime) -> Self {
        let (capacity, free) = filesystem_space(&context.paths.root);
        let free_percent = capacity
            .zip(free)
            .filter(|(capacity, _)| *capacity > 0)
            .map(|(capacity, free)| free as f64 * 100.0 / capacity as f64);
        Self {
            schema_version: STATUS_SCHEMA_VERSION,
            owning_root: context.paths.root.display().to_string(),
            daemon_identity: format!(
                "{}:{}",
                context.compile_service.identity().product,
                context.compile_service.identity().instance_id
            ),
            embedded_cache_root: context.compile_service.cache_root().display().to_string(),
            disk_policy: context.compile_service.disk_policy().clone(),
            attempted_at_ms: unix_millis(now),
            successful_at_ms: None,
            last_full_at_ms: read_last_full(&context.paths).map(unix_millis),
            kind,
            deferred_reason: None,
            filesystem_capacity_bytes: capacity,
            filesystem_free_bytes: free,
            filesystem_free_percent: free_percent,
            zccache: None,
            zccache_error: None,
            zccache_measured_at_ms: None,
            cook: ComponentOutcome::default(),
            history: ComponentOutcome::default(),
            pep517_targets: ComponentOutcome::default(),
            pep517_wheels: ComponentOutcome::default(),
            trash: ComponentOutcome::default(),
            workspace_targets: ComponentOutcome::default(),
            daemon_events: ComponentOutcome::default(),
            verdicts: ComponentOutcome::default(),
            legacy_zccache: ComponentOutcome::default(),
            toolchain_store: ComponentOutcome::default(),
            dylint_libraries: ComponentOutcome::default(),
            cargo_targets: ComponentOutcome::default(),
            retired_versions: ComponentOutcome::default(),
            eager_prune: ComponentOutcome::default(),
            retired_store_bytes: None,
            retired_store_count: None,
            consecutive_full_deferrals: 0,
        }
    }
}

pub fn status_path(paths: &SoldrPaths) -> PathBuf {
    paths
        .cache
        .join("soldr-daemon")
        .join("maintenance-status-v1.json")
}

pub fn read_status(paths: &SoldrPaths) -> Option<MaintenanceStatus> {
    let body = std::fs::read_to_string(status_path(paths)).ok()?;
    serde_json::from_str(&body).ok()
}

pub async fn run_loop(context: MaintenanceContext) {
    let paths = context.paths.clone();
    let shutdown = Arc::clone(&context.shutdown);
    run_loop_inner(&paths, shutdown, PRESSURE_INTERVAL, |kind, now| {
        let context = &context;
        async move {
            let outcome = run_once_with_lease_state(context, kind, now, true, false).await;
            let status = outcome.status;
            if kind == MaintenanceKind::Full && status.last_full_at_ms == Some(unix_millis(now)) {
                let _ = record_last_full(&context.paths, now);
            }
            let _ = persist_status(&context.paths, status);
            outcome.lease_acquired
        }
    })
    .await;
}

async fn run_loop_inner<F, Fut>(
    paths: &SoldrPaths,
    shutdown: Arc<ShutdownSignal>,
    interval_duration: Duration,
    mut run_pass: F,
) where
    F: FnMut(MaintenanceKind, SystemTime) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut last_pressure = None;
    // A persistent component failure remains visible in status, but must not
    // promote every five-minute pressure tick into another expensive full
    // scan. Successful completion has its own marker; this attempt marker is
    // only scheduling backoff.
    let mut last_full_attempt = read_last_full_attempt(paths).or_else(|| read_last_full(paths));
    // The first tick is immediate.  An absent/overdue full marker yields an
    // immediate catch-up; otherwise startup still receives a pressure pass.
    let mut interval = kernal_api::rt::tokio::time::interval(interval_duration);
    interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Skip);
    // soldr#1987: a daemon whose own executable was deleted keeps the
    // root-ownership lock forever, and nothing external can clear it --
    // `soldr daemon stop` probes the pipe while the orphan holds the
    // filesystem lock. Such a daemon can never legitimately own the root
    // again, so it stands down itself.
    let mut missing_image = crate::daemon::lifecycle::MissingImageDetector::default();
    loop {
        kernal_api::rt::tokio::select! {
            _ = shutdown.wait() => break,
            _ = interval.tick() => {}
        }
        if shutdown.is_requested() {
            break;
        }
        if missing_image.observe(crate::daemon::lifecycle::daemon_image_present()) {
            // Loud on purpose: this is the only notice that a daemon
            // disappeared on its own, and a silent exit would look like the
            // crash it is not.
            tracing::warn!(
                event = "daemon_image_deleted",
                strikes = missing_image.strikes(),
                "this daemon's executable no longer exists; releasing the soldr                  root and shutting down so a new daemon can start (soldr#1987)"
            );
            eprintln!(
                "soldr-daemon: own executable no longer exists after {} checks;                  shutting down to release the soldr root (soldr#1987)",
                missing_image.strikes()
            );
            shutdown.request_with_cause(crate::daemon::lifecycle::ShutdownCause::MissingImage);
            break;
        }
        // soldr#3164: keep this daemon's own image ledger fresh so the
        // broker's route sweep never reclaims the image a live daemon runs.
        if let Ok(executable) = std::env::current_exe() {
            crate::self_relocate::refresh_running_image_ledger(&executable);
        }
        let now = SystemTime::now();
        let kind =
            due_kind(last_full_attempt, last_pressure, now).unwrap_or(MaintenanceKind::Pressure);
        let pass_started = run_pass(kind, now).await;
        if kind == MaintenanceKind::Full && pass_started {
            last_full_attempt = Some(now);
            let _ = record_last_full_attempt(paths, now);
        }
        last_pressure = Some(now);
    }
}

pub async fn run_once(
    context: &MaintenanceContext,
    kind: MaintenanceKind,
    now: SystemTime,
) -> MaintenanceStatus {
    run_once_with_lease_state(context, kind, now, false, false)
        .await
        .status
}

struct RunOnceOutcome {
    status: MaintenanceStatus,
    lease_acquired: bool,
}

fn local_components_succeeded(status: &MaintenanceStatus) -> bool {
    status.zccache_error.is_none()
        && [
            &status.cook,
            &status.history,
            &status.pep517_targets,
            &status.pep517_wheels,
            &status.trash,
            &status.workspace_targets,
            &status.daemon_events,
            &status.verdicts,
            &status.legacy_zccache,
            &status.toolchain_store,
            &status.dylint_libraries,
            &status.cargo_targets,
            &status.retired_versions,
            &status.eager_prune,
        ]
        .iter()
        .all(|component| component.error.is_none())
}

async fn run_once_with_lease_state(
    context: &MaintenanceContext,
    kind: MaintenanceKind,
    now: SystemTime,
    scheduled: bool,
    force_toolchain_backfill: bool,
) -> RunOnceOutcome {
    let _activity = context.activity.enter();
    let mut status = MaintenanceStatus::new(context, kind, now);
    let previous = read_status(&context.paths);
    let previous_deferrals = previous
        .as_ref()
        .map_or(0, |previous| previous.consecutive_full_deferrals);
    status.consecutive_full_deferrals = previous_deferrals;
    retired_status::measure_retired(context, &mut status);
    let acquire = activity::acquire_after_store_pass(&context.paths, async {
        let full = kind == MaintenanceKind::Full
            && (!scheduled || activity::claim_full_store_attempt(&context.paths, now));
        measure_store(context, full, now, &mut status).await;
        let stopped = context.shutdown.is_requested();
        if scheduled && full && !stopped && status.zccache_error.is_none() {
            activity::record_full_store_attempt(&context.paths, now, true);
        }
    })
    .await;
    let maintenance_lease = match acquire {
        Ok(None) => {
            let previous = previous.as_ref();
            run_build_deferred_pass(
                context,
                kind,
                now,
                previous,
                force_toolchain_backfill,
                &mut status,
            )
            .await;
            return RunOnceOutcome {
                status,
                lease_acquired: false,
            };
        }
        Err(error) => {
            status.deferred_reason = Some(format!("build_lease_probe_failed: {error}"));
            return RunOnceOutcome {
                status,
                lease_acquired: false,
            };
        }
        Ok(Some(lease)) => lease,
    };
    if kind == MaintenanceKind::Full {
        status.consecutive_full_deferrals = 0;
    }

    let zccache_pressure = status
        .zccache
        .as_ref()
        .is_some_and(|report| report.pressure.is_active());
    let local_pressure = root_below_pressure_threshold(
        &context.paths,
        status.filesystem_free_bytes,
        status.filesystem_capacity_bytes,
    );
    let do_pressure_cleanup = kind == MaintenanceKind::Full || zccache_pressure || local_pressure;

    let paths = context.paths.clone();
    let db_path = context.db_path.clone();
    let shutdown = Arc::clone(&context.shutdown);
    let local = context
        .activity
        .worker(Some(maintenance_lease), move || {
            run_local_components(
                &paths,
                &db_path,
                kind,
                now,
                do_pressure_cleanup,
                scheduled,
                force_toolchain_backfill,
                &shutdown,
            )
        })
        .await;
    // `maintenance_lease` is dropped before eager prune starts so per-target
    // pruning never holds `root-maintenance.lock` (soldr#3809 / #4489).
    run_eager_prune_pass(context, now, force_toolchain_backfill, &mut status).await;
    match local {
        Ok(local) => apply_local_outcomes(context, kind, now, scheduled, local, &mut status),
        Err(error) => {
            status.deferred_reason = Some(format!("maintenance_worker_failed: {error}"));
        }
    }
    RunOnceOutcome {
        status,
        lease_acquired: true,
    }
}

/// The `build_active` branch of [`run_once_with_lease_state`]: destructive
/// collectors are deferred, but the build-safe passes and the per-target eager
/// prune still run. `status.consecutive_full_deferrals` must already hold the
/// previous pass's count.
async fn run_build_deferred_pass(
    context: &MaintenanceContext,
    kind: MaintenanceKind,
    now: SystemTime,
    previous: Option<&MaintenanceStatus>,
    force_toolchain_backfill: bool,
    status: &mut MaintenanceStatus,
) {
    // Builds defer destructive collectors, but the store coordinates
    // with builds independently (soldr#3251).
    status.deferred_reason = Some("build_active".to_string());
    let mut escape = false;
    if kind == MaintenanceKind::Full {
        status.consecutive_full_deferrals = status.consecutive_full_deferrals.saturating_add(1);
        // Run the build-safe store and retired-store sweeps once per
        // threshold on continuously building hosts (soldr#3329).
        if status.consecutive_full_deferrals >= FULL_STARVATION_DEFERRALS {
            escape = true;
            status.consecutive_full_deferrals = 0;
            status.deferred_reason = Some("build_active_starvation_escape".to_string());
        }
    }
    let store_due = escape || store_pass_due(previous, now);
    let build_safe_due =
        escape || force_toolchain_backfill || build_safe_gc::is_due(&context.paths, now);
    if store_due || build_safe_due {
        build_safe_gc::run_deferred_build_safe_pass(
            context,
            kind,
            now,
            store_due,
            force_toolchain_backfill,
            status,
        )
        .await;
    }
    // soldr#3809 / #4489: eager prune locks per target dir and never
    // waits on host-wide `build_active`, so idle targets still prune
    // while another checkout is actively building.
    run_eager_prune_pass(context, now, force_toolchain_backfill, status).await;
}

fn apply_local_outcomes(
    context: &MaintenanceContext,
    kind: MaintenanceKind,
    now: SystemTime,
    scheduled: bool,
    local: LocalOutcomes,
    status: &mut MaintenanceStatus,
) {
    status.cook = local.cook;
    status.history = local.history;
    status.pep517_targets = local.pep517_targets;
    status.pep517_wheels = local.pep517_wheels;
    status.trash = local.trash;
    status.workspace_targets = local.workspace_targets;
    status.daemon_events = local.daemon_events;
    status.verdicts = local.verdicts;
    status.legacy_zccache = local.legacy_zccache;
    status.toolchain_store = local.toolchain_store;
    status.dylint_libraries = local.dylint_libraries;
    status.cargo_targets = local.cargo_targets;
    status.retired_versions = local.retired_versions;
    if context.shutdown.is_requested() {
        // Components were left out, so this pass completed nothing.
        status.deferred_reason = Some("stopped_before_completion".to_string());
    } else if local_components_succeeded(status) {
        status.successful_at_ms = Some(unix_millis(now));
        if kind == MaintenanceKind::Full
            && (!scheduled || activity::full_store_pass_completed(&context.paths, now))
        {
            status.last_full_at_ms = Some(unix_millis(now));
        }
    } else {
        status.deferred_reason = Some("one_or_more_components_failed".to_string());
    }
}

/// Run a full pass for one explicitly supplied orphaned root.  This is the
/// only manual cross-invocation surface: it does not discover home-directory
/// siblings and refuses a root whose daemon is live.
pub async fn run_manual_root(root: PathBuf) -> Result<MaintenanceStatus, String> {
    if !root.is_absolute() {
        return Err("manual maintenance --root must be an absolute path".to_string());
    }
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|error| format!("manual maintenance root is unavailable: {error}"))?;
    if !metadata.is_dir() || crate::cache_lib::path_safety::is_link_or_reparse(&metadata) {
        return Err("manual maintenance --root must name a real directory, not a link".to_string());
    }
    let root = std::fs::canonicalize(root)
        .map_err(|error| format!("canonicalize manual maintenance root: {error}"))?;
    let paths = SoldrPaths::with_root(root);
    let _validated_root =
        crate::cache_lib::path_safety::validate_owned_directory(&paths.root, &paths.root)
            .map_err(|error| format!("unsafe manual maintenance root: {error}"))?;
    let _root_owner = crate::daemon::lifecycle::OfflineRootGuard::try_acquire(&paths)
        .map_err(|error| format!("acquire root ownership: {error}"))?
        .ok_or_else(|| "refusing orphan-root maintenance: root ownership is busy".to_string())?;
    if let Some(owner) = crate::daemon::other_generations::recorded_generation_owners(&paths)
        .into_iter()
        .find(|owner| crate::daemon::lifecycle::pid_is_alive(owner.pid.get()))
    {
        return Err(format!(
            "refusing orphan-root maintenance: daemon pid {} still owns generation {}",
            owner.pid,
            owner.generation()
        ));
    }
    if let Some(pid) = crate::daemon::lifecycle::claimed_daemon_occupies_route(&paths) {
        return Err(format!(
            "refusing orphan-root maintenance: daemon pid {pid} owns {}",
            paths.root.display()
        ));
    }
    std::fs::create_dir_all(&paths.cache)
        .map_err(|error| format!("create maintenance cache root: {error}"))?;
    let db_path = crate::cache_lib::builds_db(&paths);
    let targets_db = crate::cache_lib::targets_db_path(&paths);
    TargetRegistry::open(&targets_db)
        .map_err(|error| format!("open maintenance targets database: {error}"))?;
    crate::daemon::test_point::reached("manual_before_service");
    // Opening the store cannot be abandoned half way, so do not begin it.
    if crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&paths) {
        return Err("stopping orphan-root maintenance: a daemon is waiting for this root".into());
    }
    let service = Arc::new(
        SoldrZccacheService::start(&paths)
            .await
            .map_err(|error| error.to_string())?,
    );
    // A daemon that starts meanwhile waits for this root: finish early for it.
    let shutdown = Arc::new(ShutdownSignal::default());
    let waited_root = paths.clone();
    shutdown.stop_when(move || {
        crate::daemon::lifecycle::OfflineRootGuard::daemon_is_waiting(&waited_root)
    });
    let context = MaintenanceContext {
        paths: paths.clone(),
        db_path,
        compile_service: Arc::clone(&service),
        shutdown,
        activity: MaintenanceActivity::default(),
    };
    let now = SystemTime::now();
    let status = run_once_with_lease_state(&context, MaintenanceKind::Full, now, false, true)
        .await
        .status;
    drop(context);
    if status.successful_at_ms.is_some() {
        record_last_full(&paths, now).map_err(|error| error.to_string())?;
    }
    let status = persist_status(&paths, status).map_err(|error| error.to_string())?;
    if let Ok(service) = Arc::try_unwrap(service) {
        service
            .shutdown(zccache::embedded::ShutdownMode::Graceful)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(status)
}

/// Build-safe, lease-free eager keep-latest prune pass (soldr#3809).
async fn run_eager_prune_pass(
    context: &MaintenanceContext,
    now: SystemTime,
    force: bool,
    status: &mut MaintenanceStatus,
) {
    if !force && !eager_prune::is_due(&context.paths, now) {
        return;
    }
    let paths = context.paths.clone();
    let targets_db = crate::cache_lib::targets_db(&context.paths);
    let shutdown = Arc::clone(&context.shutdown);
    match context
        .activity
        .worker(None, move || {
            eager_prune::run_if_due(&paths, &targets_db, now, force, &|| shutdown.is_requested())
        })
        .await
    {
        Ok(outcome) => status.eager_prune = outcome,
        Err(error) => {
            status.eager_prune.error = Some(format!("eager_prune_worker_failed: {error}"));
        }
    }
}

/// Run the embedded store's disk pass and record its report or error.
async fn measure_store(
    context: &MaintenanceContext,
    full: bool,
    now: SystemTime,
    status: &mut MaintenanceStatus,
) {
    // Once started the store walk cannot be abandoned: dropping the wait would
    // release the root while the walk still writes under it (soldr#5310).
    if context.shutdown.is_requested() {
        return;
    }
    let service = Arc::clone(&context.compile_service);
    let report = context
        .activity
        .store(async move { service.maintain_disk(full).await })
        .await;
    match report {
        Ok(Ok(report)) => {
            status.zccache = Some(report);
            status.zccache_measured_at_ms = Some(unix_millis(now));
        }
        Ok(Err(error)) => status.zccache_error = Some(error.to_string()),
        Err(error) => status.zccache_error = Some(format!("store_worker_failed: {error}")),
    }
}

/// Whether a pass deferred by an active build should still run the store pass
/// (soldr#3251).
///
/// Throttled to [`STORE_PASS_INTERVAL`] from the last measurement. The
/// exception is a store the last measurement put at or over its budget: that
/// runs every tick, because it is exactly the store a busy host lets grow.
fn store_pass_due(previous: Option<&MaintenanceStatus>, now: SystemTime) -> bool {
    let Some(previous) = previous else {
        return true;
    };
    let (Some(report), Some(measured_at)) =
        (previous.zccache.as_ref(), previous.zccache_measured_at_ms)
    else {
        return true;
    };
    if report.usage_after_bytes >= report.budget_bytes {
        return true;
    }
    unix_millis(now).saturating_sub(measured_at) >= STORE_PASS_INTERVAL.as_millis() as i64
}

/// The daemon's reclamation plan for one tick kind.
fn daemon_policy_actions(
    config: crate::core::SoldrConfig,
    kind: MaintenanceKind,
) -> Vec<crate::cache_lib::gc_policy::EvictionAction> {
    let policy_context = crate::cache_lib::gc_policy::GcContext {
        driver: crate::cache_lib::gc_policy::Driver::Daemon,
        tick: if kind == MaintenanceKind::Full {
            crate::cache_lib::gc_policy::TickKind::Full
        } else {
            crate::cache_lib::gc_policy::TickKind::Pressure
        },
        free_by_volume: Vec::new(),
        config,
        daemon_events_available: true,
        daemon_live: true,
    };
    crate::cache_lib::gc_policy::plan(&crate::cache_lib::gc_policy::registry(), &policy_context)
}

/// Reclaim retired embedded stores and legacy identity roots, when the plan
/// calls for it.
fn legacy_zccache_outcome(
    paths: &SoldrPaths,
    kind: MaintenanceKind,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
) -> Option<ComponentOutcome> {
    let action = policy_actions.iter().find(|action| {
        action.category_id == crate::cache_lib::gc_policy::GcCategoryId::LegacyZccache
    })?;
    let default_age = if kind == MaintenanceKind::Full {
        FULL_STALE_AGE
    } else {
        PRESSURE_STALE_AGE
    };
    let legacy = crate::zccache_embedded::sweep_legacy_cache_roots(
        paths,
        now,
        action.older_than.unwrap_or(default_age),
    );
    Some(ComponentOutcome {
        items_removed: legacy.removed as u64,
        bytes_reclaimed: legacy.bytes_reclaimed,
        error: (legacy.failed > 0).then(|| format!("{} legacy roots retained", legacy.failed)),
    })
}

#[derive(Default)]
struct LocalOutcomes {
    cook: ComponentOutcome,
    history: ComponentOutcome,
    pep517_targets: ComponentOutcome,
    pep517_wheels: ComponentOutcome,
    trash: ComponentOutcome,
    workspace_targets: ComponentOutcome,
    daemon_events: ComponentOutcome,
    verdicts: ComponentOutcome,
    legacy_zccache: ComponentOutcome,
    toolchain_store: ComponentOutcome,
    dylint_libraries: ComponentOutcome,
    cargo_targets: ComponentOutcome,
    retired_versions: ComponentOutcome,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal maintenance worker entry point"
)]
fn run_local_components(
    paths: &SoldrPaths,
    db_path: &DbPath<BuildsDomain>,
    kind: MaintenanceKind,
    now: SystemTime,
    pressure: bool,
    scheduled: bool,
    force_toolchain_backfill: bool,
    shutdown: &ShutdownSignal,
) -> LocalOutcomes {
    let mut out = LocalOutcomes::default();
    let config = paths.load_config();
    let policy_actions = daemon_policy_actions(config.as_ref().cloned().unwrap_or_default(), kind);
    use crate::cache_lib::gc_policy::GcCategoryId;
    let has_action =
        |id: GcCategoryId| policy_actions.iter().any(|action| action.category_id == id);
    // soldr#3329: retired stores have zero hit value, so they are reclaimed
    // before any collector that evicts live cache content.
    if let Some(legacy) = legacy_zccache_outcome(paths, kind, now, &policy_actions) {
        out.legacy_zccache = legacy;
    }
    // soldr#4518: throttled, build-safe toolchain dedupe backfill + GC.
    out.toolchain_store =
        toolchain_backfill::run_if_due(paths, now, force_toolchain_backfill, &|| {
            shutdown.is_requested()
        });
    // soldr#4746: throttled, build-safe GC for dylint libraries, non-PEP517
    // cargo-target buckets, and retired v<X.Y.Z> dirs.
    let build_safe = build_safe_gc::run_if_due(
        paths,
        now,
        force_toolchain_backfill,
        &policy_actions,
        false,
        &|| shutdown.is_requested(),
    );
    out.dylint_libraries = build_safe.dylint_libraries;
    out.cargo_targets = build_safe.cargo_targets;
    out.retired_versions = build_safe.retired_versions;
    match &config {
        Ok(config) if has_action(GcCategoryId::Cook) && !shutdown.is_requested() => {
            let cook = crate::cache_lib::cook_gc::cook_evict_pass_yielding(
                paths,
                &config.cook,
                policy_actions
                    .iter()
                    .find(|action| action.category_id == GcCategoryId::Cook)
                    .and_then(|action| action.older_than),
                &|| shutdown.is_requested(),
            );
            out.cook = ComponentOutcome {
                items_removed: (cook.time_evicted + cook.size_evicted + cook.quarantine_evicted)
                    as u64,
                bytes_reclaimed: cook.bytes_freed,
                error: (cook.errors > 0).then(|| format!("{} cook eviction errors", cook.errors)),
            };
        }
        Ok(_) => {}
        Err(error) => {
            let message = Some(format!("invalid_config: {error}"));
            out.cook.error = message.clone();
            out.workspace_targets.error = message;
        }
    }

    out.history = history_outcome(paths, db_path, now, shutdown);

    if has_action(GcCategoryId::Pep517Targets) && !shutdown.is_requested() {
        (out.pep517_targets, out.pep517_wheels) =
            build_safe_gc::sweep_pep517(paths, now, &policy_actions);
    }

    if has_action(GcCategoryId::Trash) && !shutdown.is_requested() {
        match crate::cache_lib::trash_gc::sweep_trash(paths) {
            Ok(trash) => {
                out.trash.items_removed = trash.removed;
                out.trash.error = (trash.retained > 0)
                    .then(|| format!("{} trash entries retained", trash.retained));
            }
            Err(error) => out.trash.error = Some(error.to_string()),
        }
    }

    if let Ok(config) = &config {
        if has_action(GcCategoryId::WorkspaceTargets) && !shutdown.is_requested() {
            out.workspace_targets =
                sweep_workspace_targets(paths, config, kind, &|| shutdown.is_requested());
        }
    }
    if has_action(GcCategoryId::DaemonEvents) && !shutdown.is_requested() {
        // Defer scheduled background table pruning on the immediate t=0 startup
        // tick so fresh daemon bringup never races immediate CLI queries (e.g.
        // `soldr logs show`), while explicit `run_once` / `run_manual_root`
        // passes and all subsequent 5-minute idle ticks purge immediately.
        let run_db_purge =
            !scheduled || read_status(paths).is_some() || read_last_full_attempt(paths).is_some();
        if run_db_purge {
            out.daemon_events = state_db_purge::run_idle_state_db_purge(
                paths, db_path, kind, now, pressure, shutdown,
            );
        }
    }
    if !shutdown.is_requested() {
        out.verdicts = state_db_purge::run_verdicts_sweep(paths, now, &policy_actions);
    }
    out
}

fn history_outcome(
    paths: &SoldrPaths,
    db_path: &DbPath<BuildsDomain>,
    now: SystemTime,
    shutdown: &ShutdownSignal,
) -> ComponentOutcome {
    if shutdown.is_requested() {
        return ComponentOutcome::default();
    }
    let history = history_gc::sweep_yielding(
        paths,
        db_path,
        &history_gc::HistoryGcOptions {
            now,
            max_age: history_gc::DEFAULT_MAX_AGE,
            max_bytes: history_gc::DEFAULT_MAX_BYTES,
            migrate_pre_redaction: true,
        },
        &|| shutdown.is_requested(),
    );
    ComponentOutcome {
        items_removed: (history.age_removed
            + history.size_removed
            + history.migration_removed
            + history.legacy_files_removed) as u64,
        bytes_reclaimed: history.bytes_reclaimed,
        error: (history.failed > 0).then(|| format!("{} history deletion errors", history.failed)),
    }
}

/// The daemon's periodic `target/` eviction pass.
///
/// Snapshot-and-release, scan/delete, then bounded bookkeeping (#2224).
/// SQLite connections no longer own redb's exclusive whole-file lock.
/// Keeping the filesystem phase outside database work still prevents an
/// unbounded scan or deletion from extending a write transaction; an open
/// connection by itself does not exclude other readers or writers.
pub(crate) fn sweep_workspace_targets(
    paths: &SoldrPaths,
    config: &crate::core::SoldrConfig,
    kind: MaintenanceKind,
    give_way: &dyn Fn() -> bool,
) -> ComponentOutcome {
    let db_path = crate::cache_lib::targets_db_path(paths);
    let options = GcOptions {
        older_than_seconds: if kind == MaintenanceKind::Full {
            FULL_STALE_AGE.as_secs()
        } else {
            PRESSURE_STALE_AGE.as_secs()
        }
        .max(config.auto_gc.min_age_secs),
        larger_than_bytes: 0,
        dev_roots: configured_gc_roots(config),
        dry_run: false,
    };
    // Phase 1 — open, snapshot the rows, drop the handle before returning.
    let report = match gc::scan_released(&db_path, &options) {
        Ok(report) => report,
        Err(error) => {
            return ComponentOutcome {
                error: Some(error.to_string()),
                ..ComponentOutcome::default()
            };
        }
    };
    // Phase 2 — sizing and recursive deletion, with no database handle
    // held. The long, unbounded part of the sweep lives entirely here.
    fs_phase_barrier();
    let outcomes: Vec<_> = report
        .candidates
        .into_iter()
        .take_while(|_| !give_way() && !crate::cache_lib::build_active::any_waiting(paths))
        .map(gc::delete_candidate_dir)
        .collect();
    // Phase 3 — bounded reopen: every directory is already gone, so this
    // is one write txn per deleted row and nothing else.
    let registry = match TargetRegistry::open(&db_path) {
        Ok(registry) => registry,
        Err(error) => {
            return ComponentOutcome {
                error: Some(error.to_string()),
                ..ComponentOutcome::default()
            };
        }
    };
    let applied = gc::apply_purge_outcomes(&registry, outcomes);
    drop(registry);
    match applied {
        Ok(report) => ComponentOutcome {
            items_removed: report.succeeded_count as u64,
            bytes_reclaimed: report.reclaimed_bytes,
            error: (report.failed_count > 0)
                .then(|| format!("{} workspace target deletion errors", report.failed_count)),
        },
        Err(error) => ComponentOutcome {
            error: Some(error.to_string()),
            ..ComponentOutcome::default()
        },
    }
}

/// Test seam marking the start of the handle-free filesystem phase.
///
/// A real sweep's phase 2 is slow because it is deleting gigabytes; a test
/// cannot wait for that and cannot make it deterministic. Instead the test
/// binary parks here until the sibling process has finished proving the
/// state DB is reachable, which asserts the property directly ("no handle
/// is held during phase 2") instead of racing it.
///
/// Compiled only into the test binary — the shipping daemon calls the
/// no-op below.
#[cfg(test)]
fn fs_phase_barrier() {
    let Some(dir) = soldr_core::core::EnvKey::SoldrTestSweepFsBarrierDir
        .get_os()
        .map(PathBuf::from)
    else {
        return;
    };
    let _ = std::fs::write(dir.join("sweeping"), b"");
    // No self-release deadline: releasing early let phase 3 reopen the
    // store while the parent's zero-busy-timeout probe was still writing,
    // which a loaded host turned into a spurious SQLITE_BUSY. The parent
    // always writes `release`; a hang is bounded by nextest's slow-timeout.
    let release = dir.join("release");
    while !release.exists() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(not(test))]
fn fs_phase_barrier() {}

fn configured_gc_roots(config: &crate::core::SoldrConfig) -> Vec<PathBuf> {
    let configured = config
        .gc
        .allowlist_roots
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|root| !root.trim().is_empty())
        .map(|root| crate::core::expand_user_home(&root))
        .collect::<Vec<_>>();
    if !configured.is_empty() {
        return configured;
    }
    crate::core::user_home_dir()
        .map(|home| vec![home.join("dev")])
        .unwrap_or_default()
}

fn root_below_pressure_threshold(
    paths: &SoldrPaths,
    free_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
) -> bool {
    let Ok(config) = paths.load_config() else {
        return false;
    };
    config.auto_gc.enabled
        && free_bytes.is_some_and(|free| {
            free < crate::cache_lib::auto_gc::free_space_thresholds(&config.auto_gc, capacity_bytes)
                .0
        })
}

pub fn due_kind(
    last_full: Option<SystemTime>,
    last_pressure: Option<SystemTime>,
    now: SystemTime,
) -> Option<MaintenanceKind> {
    let full_due = last_full
        .is_none_or(|last| now.duration_since(last).unwrap_or(FULL_INTERVAL) >= FULL_INTERVAL);
    if full_due {
        return Some(MaintenanceKind::Full);
    }
    let pressure_due = last_pressure.is_none_or(|last| {
        now.duration_since(last).unwrap_or(PRESSURE_INTERVAL) >= PRESSURE_INTERVAL
    });
    pressure_due.then_some(MaintenanceKind::Pressure)
}

#[cfg(test)]
#[path = "maintenance_tests.rs"]
mod tests;
