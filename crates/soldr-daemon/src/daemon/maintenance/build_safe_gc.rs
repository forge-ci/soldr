//! Build-safe, throttled GC for soldr-owned directories whose eviction is
//! individually locked and does not require the host-wide root lease
//! (soldr#4746).
//!
//! Runs in both the normal maintenance pass and the `build_active` deferred
//! path so continuously building workstations never starve reclamation of:
//! - `<root>/dylint/libraries/*` (per-key lock + `.cargo-lock`)
//! - `<root>/cargo-target/*` excluding `pep517` (per-target `.cargo-lock`)
//! - `<root>/v<X.Y.Z>` retired version directories (running + 1 previous +
//!   live process / ledger / lock / 3d TTL protected)
//! - `<root>/cargo-target/pep517/*` (per-target `.cargo-lock`)

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cache_lib::state_store::{BuildsDomain, DbPath};
use crate::core::SoldrPaths;

use super::{
    atomic_write, daemon_policy_actions, legacy_zccache_outcome, measure_store, state_db_purge,
    toolchain_backfill, unix_millis, ComponentOutcome, MaintenanceContext, MaintenanceKind,
    MaintenanceStatus,
};

#[cfg(test)]
static TEST_HISTORY_MAX_BYTES_OVERRIDE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn build_safe_history_max_bytes() -> u64 {
    #[cfg(test)]
    {
        let override_bytes =
            TEST_HISTORY_MAX_BYTES_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
        if override_bytes > 0 {
            return override_bytes;
        }
    }
    crate::daemon::history_gc::DEFAULT_MAX_BYTES
}

/// Enforce the 1 GiB history retention cap on completed (`.complete-v2`)
/// archives while builds hold `build_active` (soldr#5768, T6-5).
///
/// Active/in-progress `.publishing-v2` archives are strictly preserved by
/// `history_gc::sweep_yielding`, and one-time migrations / age eviction remain
/// owned by the idle pass.
pub(super) fn sweep_published_history_cap(
    paths: &SoldrPaths,
    db_path: &DbPath<BuildsDomain>,
    now: SystemTime,
    max_bytes: u64,
    should_stop: &dyn Fn() -> bool,
) -> ComponentOutcome {
    if should_stop() {
        return ComponentOutcome::default();
    }
    let history = crate::daemon::history_gc::sweep_yielding(
        paths,
        db_path,
        &crate::daemon::history_gc::HistoryGcOptions {
            now,
            max_age: Duration::MAX,
            max_bytes,
            migrate_pre_redaction: false,
        },
        should_stop,
    );
    ComponentOutcome {
        items_removed: history.size_removed as u64,
        bytes_reclaimed: history.bytes_reclaimed,
        error: (history.failed > 0).then(|| format!("{} history deletion errors", history.failed)),
    }
}

/// Minimum cadence between automatic build-safe GC passes (1 hour).
pub(super) const BUILD_SAFE_GC_INTERVAL: Duration = Duration::from_secs(60 * 60);
const BUILD_SAFE_GC_MARKER: &str = "last-build-safe-gc-v1";

#[derive(Default)]
pub(super) struct BuildSafeGcOutcomes {
    pub(super) dylint_libraries: ComponentOutcome,
    pub(super) cargo_targets: ComponentOutcome,
    pub(super) retired_versions: ComponentOutcome,
    pub(super) pep517_targets: ComponentOutcome,
}

pub(super) fn marker_path(paths: &SoldrPaths) -> PathBuf {
    paths.cache.join("soldr-daemon").join(BUILD_SAFE_GC_MARKER)
}

pub(super) fn read_last_run(paths: &SoldrPaths) -> Option<SystemTime> {
    let value = std::fs::read_to_string(marker_path(paths)).ok()?;
    let millis = value.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

pub(super) fn record_last_run(paths: &SoldrPaths, now: SystemTime) -> std::io::Result<()> {
    let path = marker_path(paths);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    atomic_write(&path, format!("{}\n", unix_millis(now)).as_bytes())
}

pub(super) fn is_due(paths: &SoldrPaths, now: SystemTime) -> bool {
    read_last_run(paths).is_none_or(|last| {
        now.duration_since(last).unwrap_or(BUILD_SAFE_GC_INTERVAL) >= BUILD_SAFE_GC_INTERVAL
    })
}

pub(super) fn sweep_pep517(
    paths: &SoldrPaths,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
    should_stop: &dyn Fn() -> bool,
) -> (ComponentOutcome, ComponentOutcome) {
    if should_stop() {
        return (ComponentOutcome::default(), ComponentOutcome::default());
    }
    let max_age = policy_actions
        .iter()
        .find(|action| {
            action.category_id == crate::cache_lib::gc_policy::GcCategoryId::Pep517Targets
        })
        .and_then(|action| action.older_than)
        .unwrap_or(crate::cache_lib::pep517_gc::PRESSURE_MAX_AGE);
    let targets = sweep_pep517_targets(paths, now, policy_actions);
    if should_stop() {
        return (targets, ComponentOutcome::default());
    }
    let wheels = crate::cache_lib::pep517_gc::sweep_wheels(paths, now, max_age);
    let wheels_outcome = ComponentOutcome {
        items_removed: wheels.removed as u64,
        bytes_reclaimed: wheels.bytes_reclaimed,
        error: (wheels.failed > 0).then(|| format!("{} PEP517 wheel errors", wheels.failed)),
    };
    (targets, wheels_outcome)
}

pub(super) fn sweep_pep517_targets(
    paths: &SoldrPaths,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
) -> ComponentOutcome {
    let max_age = policy_actions
        .iter()
        .find(|action| {
            action.category_id == crate::cache_lib::gc_policy::GcCategoryId::Pep517Targets
        })
        .and_then(|action| action.older_than)
        .unwrap_or(crate::cache_lib::pep517_gc::PRESSURE_MAX_AGE);
    let pep = crate::cache_lib::pep517_gc::sweep(paths, now, max_age);
    ComponentOutcome {
        items_removed: pep.removed as u64,
        bytes_reclaimed: pep.bytes_reclaimed,
        error: (pep.failed > 0).then(|| format!("{} PEP517 target errors", pep.failed)),
    }
}

/// Run the build-safe collectors when overdue or forced, persisting the
/// throttle marker on completion unless `should_stop` triggers first.
pub(super) fn run_if_due(
    paths: &SoldrPaths,
    now: SystemTime,
    force: bool,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
    include_pep517: bool,
    should_stop: &dyn Fn() -> bool,
) -> BuildSafeGcOutcomes {
    let mut out = BuildSafeGcOutcomes::default();
    if should_stop() || (!force && !is_due(paths, now)) {
        return out;
    }

    let dylint = crate::cache_lib::dylint_libraries_gc::sweep_default(paths, now);
    out.dylint_libraries = ComponentOutcome {
        items_removed: dylint.removed as u64,
        bytes_reclaimed: dylint.bytes_reclaimed,
        error: (dylint.failed > 0)
            .then(|| format!("{} dylint library eviction errors", dylint.failed)),
    };

    if should_stop() {
        return out;
    }
    let cargo_targets = crate::cache_lib::cargo_target_gc::sweep_default(paths, now);
    out.cargo_targets = ComponentOutcome {
        items_removed: cargo_targets.removed as u64,
        bytes_reclaimed: cargo_targets.bytes_reclaimed,
        error: (cargo_targets.failed > 0)
            .then(|| format!("{} cargo-target eviction errors", cargo_targets.failed)),
    };

    if should_stop() {
        return out;
    }
    let protected_exes: Vec<PathBuf> =
        crate::daemon::other_generations::recorded_generation_owners(paths)
            .into_iter()
            .filter(|owner| crate::daemon::lifecycle::pid_is_alive(owner.pid.get()))
            .map(|owner| owner.exe.into_path_buf())
            .collect();
    let retired = crate::cache_lib::retired_versions_gc::sweep_default(paths, now, &protected_exes);
    // Shim images live inside the version directories, the running one's
    // included, so they are reported with them.
    use crate::cache_lib::shim_images_gc;
    let running: Vec<_> = protected_exes
        .iter()
        .map(crate::core::NormalizedPath::new)
        .collect();
    let images = shim_images_gc::sweep(paths, now, shim_images_gc::MAX_AGE, &running);
    let failed = retired.failed + images.failed;
    out.retired_versions = ComponentOutcome {
        items_removed: (retired.removed + images.removed) as u64,
        bytes_reclaimed: retired.bytes_reclaimed + images.bytes_reclaimed,
        error: (failed > 0).then(|| format!("{failed} retired version or shim image errors")),
    };

    if include_pep517 && !should_stop() {
        out.pep517_targets = sweep_pep517_targets(paths, now, policy_actions);
    }

    if !should_stop() {
        if let Err(error) = record_last_run(paths, now) {
            kernal_api::log::tracing::warn!(%error, "could not record build-safe GC timestamp");
        }
    }
    out
}

/// The part of a pass that is safe while builds hold the root lease
/// (soldr#3251, soldr#4746).
///
/// The embedded store serializes its own eviction against publication and cache
/// hits (zccache#1148). Retired version stores, toolchain dedupe, and our
/// individually locked build-safe collectors (`dylint_libraries`,
/// `cargo_targets`, `retired_versions`, `pep517_targets`) never require the
/// host-wide exclusive root lease.
pub(super) async fn run_deferred_build_safe_pass(
    context: &MaintenanceContext,
    kind: MaintenanceKind,
    now: SystemTime,
    run_store: bool,
    force: bool,
    status: &mut MaintenanceStatus,
) {
    if context.shutdown.is_requested() {
        return;
    }
    if run_store && status.zccache_measured_at_ms.is_none() && status.zccache_error.is_none() {
        measure_store(context, false, now, status).await;
    }
    if context.shutdown.is_requested() {
        return;
    }
    let paths = context.paths.clone();
    let db_path = context.db_path.clone();
    let shutdown = Arc::clone(&context.shutdown);
    let work = context
        .activity
        .worker(None, move || {
            if shutdown.is_requested() {
                return (
                    None,
                    ComponentOutcome::default(),
                    BuildSafeGcOutcomes::default(),
                    ComponentOutcome::default(),
                    ComponentOutcome::default(),
                );
            }
            let config = paths.load_config().unwrap_or_default();
            let policy_actions = daemon_policy_actions(config, kind);
            let legacy = (run_store && !shutdown.is_requested())
                .then(|| legacy_zccache_outcome(&paths, kind, now, &policy_actions))
                .flatten();
            let toolchain =
                toolchain_backfill::run_if_due(&paths, now, force, &|| shutdown.is_requested());
            let build_safe = run_if_due(&paths, now, force, &policy_actions, true, &|| {
                shutdown.is_requested()
            });
            // soldr#5768 (T6-5): enforce the 1 GiB cap on published archives
            // during sustained builds without touching `.publishing` dirs.
            let history = sweep_published_history_cap(
                &paths,
                &db_path,
                now,
                build_safe_history_max_bytes(),
                &|| shutdown.is_requested(),
            );
            // soldr#5768 (T6-1), soldr#5833 (Adv-6.13): non-blocking PASSIVE
            // WAL checkpoint across SQLite stores during active builds,
            // yielding to both shutdown and in-flight compiles so checkpoint
            // passes never contend with active compilation waves.
            let wal_should_yield =
                || shutdown.is_requested() || crate::daemon::inflight_compiles::count() > 0;
            let wal_ckpt = state_db_purge::checkpoint_all_wal_stores_passive(
                &paths,
                &db_path,
                &wal_should_yield,
            );
            (legacy, toolchain, build_safe, history, wal_ckpt)
        })
        .await;
    match work {
        Ok((legacy, toolchain, build_safe, history, wal_ckpt)) => {
            if let Some(outcome) = legacy {
                status.legacy_zccache = outcome;
            }
            status.toolchain_store = toolchain;
            status.dylint_libraries = build_safe.dylint_libraries;
            status.cargo_targets = build_safe.cargo_targets;
            status.retired_versions = build_safe.retired_versions;
            status.pep517_targets = build_safe.pep517_targets;
            status.history = history;
            if let Some(error) = wal_ckpt.error {
                match status.daemon_events.error.as_mut() {
                    Some(existing) => {
                        existing.push_str("; ");
                        existing.push_str(&error);
                    }
                    None => status.daemon_events.error = Some(error),
                }
            }
        }
        Err(error) => {
            status.legacy_zccache.error = Some(format!("legacy_sweep_worker_failed: {error}"));
            status.toolchain_store.error =
                Some(format!("toolchain_backfill_worker_failed: {error}"));
            status.dylint_libraries.error = Some(format!("build_safe_gc_worker_failed: {error}"));
            status.cargo_targets.error = Some(format!("build_safe_gc_worker_failed: {error}"));
            status.retired_versions.error = Some(format!("build_safe_gc_worker_failed: {error}"));
            status.history.error = Some(format!("build_safe_gc_worker_failed: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::maintenance::tests::completed_pass;
    use crate::daemon::maintenance::{run_once, MaintenanceActivity, ShutdownSignal};
    use crate::zccache_embedded::SoldrZccacheService;
    use std::path::Path;

    /// soldr#4746: legacy maintenance-status-v1.json files written before the
    /// `dylint_libraries`, `cargo_targets`, and `retired_versions` fields
    /// existed still deserialize cleanly with default zero outcomes.
    #[test]
    fn old_status_json_without_build_safe_gc_fields_deserializes() {
        let mut legacy = serde_json::to_value(completed_pass(100, 1 << 30)).expect("encode");
        let object = legacy.as_object_mut().expect("status object");
        for field in ["dylint_libraries", "cargo_targets", "retired_versions"] {
            assert!(object.remove(field).is_some(), "{field} must be serialized");
        }
        let decoded: MaintenanceStatus =
            serde_json::from_value(legacy).expect("old status decodes");
        assert_eq!(decoded.dylint_libraries, ComponentOutcome::default());
        assert_eq!(decoded.cargo_targets, ComponentOutcome::default());
        assert_eq!(decoded.retired_versions, ComponentOutcome::default());
    }

    fn age_tree_at(root: &Path, when: SystemTime) {
        let stamp = kernal_api::fs::FileTime::from_system_time(when);
        let mut entries = vec![root.to_path_buf()];
        let mut index = 0;
        while index < entries.len() {
            if entries[index].is_dir() {
                for entry in std::fs::read_dir(&entries[index]).expect("read tree") {
                    entries.push(entry.expect("entry").path());
                }
            }
            index += 1;
        }
        for path in entries.iter().rev() {
            kernal_api::fs::set_file_mtime(path, stamp).expect("age entry");
        }
    }

    struct BuildSafeGcFixture {
        stale_dylint: PathBuf,
        fresh_dylint: PathBuf,
        stale_cargo_target: PathBuf,
        stale_pep517: PathBuf,
        current_ver: PathBuf,
        prev_ver: PathBuf,
        retired_ver: PathBuf,
    }

    fn seed_build_safe_gc_fixture(paths: &SoldrPaths, t0: SystemTime) -> BuildSafeGcFixture {
        let day = Duration::from_secs(24 * 60 * 60);
        let stale_dylint = paths
            .root
            .join("dylint/libraries/nightly-x86_64-unknown-linux-gnu-1111111111111111");
        std::fs::create_dir_all(stale_dylint.join("release")).expect("dylint dir");
        std::fs::write(stale_dylint.join("release/liblint.so"), vec![b'd'; 2048])
            .expect("dylint file");
        age_tree_at(&stale_dylint, t0 - 10 * day);

        let fresh_dylint = paths
            .root
            .join("dylint/libraries/nightly-x86_64-unknown-linux-gnu-2222222222222222");
        std::fs::create_dir_all(fresh_dylint.join("release")).expect("fresh dylint");
        std::fs::write(fresh_dylint.join("release/liblint.so"), b"keep").expect("fresh file");
        age_tree_at(&fresh_dylint, t0 - day);

        let stale_cargo_target = paths.root.join("cargo-target/zccache/rust-lint");
        std::fs::create_dir_all(stale_cargo_target.join("debug")).expect("cargo target");
        std::fs::write(
            stale_cargo_target.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172",
        )
        .expect("tag");
        std::fs::write(
            stale_cargo_target.join("debug/artifact.rlib"),
            vec![b'c'; 4096],
        )
        .expect("artifact");
        age_tree_at(&stale_cargo_target, t0 - 5 * day);

        let stale_pep517 = paths.root.join("cargo-target/pep517/old-proj");
        std::fs::create_dir_all(&stale_pep517).expect("pep517 target");
        std::fs::write(stale_pep517.join("blob.bin"), vec![b'p'; 1024]).expect("pep517 blob");
        age_tree_at(&stale_pep517, t0 - 5 * day);

        let current_ver = paths
            .root
            .join(format!("v{}", crate::core::MANAGED_SHIM_VERSION));
        let prev_ver = paths.root.join("v0.1.1");
        let retired_ver = paths.root.join("v0.1.0");
        for (dir, size) in [
            (&current_ver, 128usize),
            (&prev_ver, 128),
            (&retired_ver, 3072),
        ] {
            std::fs::create_dir_all(dir.join("shims")).expect("ver shims");
            std::fs::write(dir.join("shims/rustc"), vec![b'v'; size]).expect("shim");
            age_tree_at(dir, t0 - 10 * day);
        }

        BuildSafeGcFixture {
            stale_dylint,
            fresh_dylint,
            stale_cargo_target,
            stale_pep517,
            current_ver,
            prev_ver,
            retired_ver,
        }
    }

    /// soldr#4746: `dylint_libraries`, `cargo_targets`, `retired_versions`, and
    /// `pep517_targets` are individually locked and build-safe, so daemon
    /// maintenance runs them even when a build holds the host-wide root lease
    /// (`build_active`), and throttles subsequent runs within 1h.
    #[test]
    fn run_once_runs_build_safe_gc_even_while_build_holds_root_lease() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("owned"));
            std::fs::create_dir_all(&paths.root).expect("root");
            let day = Duration::from_secs(24 * 60 * 60);
            let t0 = UNIX_EPOCH + 200 * day;
            let fx = seed_build_safe_gc_fixture(&paths, t0);

            let service = Arc::new(
                SoldrZccacheService::start(&paths)
                    .await
                    .expect("start embedded zccache service"),
            );
            let context = MaintenanceContext {
                paths: paths.clone(),
                db_path: crate::cache_lib::builds_db(&paths),
                compile_service: Arc::clone(&service),
                shutdown: Arc::new(ShutdownSignal::default()),
                activity: MaintenanceActivity::default(),
            };

            let build = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 13)
                .expect("build lease");
            let deferred = run_once(&context, MaintenanceKind::Pressure, t0).await;
            assert_eq!(deferred.deferred_reason.as_deref(), Some("build_active"));
            assert_eq!(deferred.dylint_libraries.error, None, "{deferred:?}");
            assert_eq!(deferred.dylint_libraries.items_removed, 1, "{deferred:?}");
            assert!(deferred.dylint_libraries.bytes_reclaimed >= 2048);
            assert_eq!(deferred.cargo_targets.error, None, "{deferred:?}");
            assert_eq!(deferred.cargo_targets.items_removed, 1, "{deferred:?}");
            assert!(deferred.cargo_targets.bytes_reclaimed >= 4096);
            assert_eq!(deferred.retired_versions.error, None, "{deferred:?}");
            assert_eq!(deferred.retired_versions.items_removed, 1, "{deferred:?}");
            assert!(deferred.retired_versions.bytes_reclaimed >= 3072);
            assert_eq!(deferred.pep517_targets.error, None, "{deferred:?}");
            assert_eq!(deferred.pep517_targets.items_removed, 1, "{deferred:?}");
            assert!(deferred.pep517_targets.bytes_reclaimed >= 1024);

            assert!(!fx.stale_dylint.exists());
            assert!(fx.fresh_dylint.is_dir());
            assert!(!fx.stale_cargo_target.exists());
            assert!(!fx.stale_pep517.exists());
            assert!(!fx.retired_ver.exists());
            assert!(fx.prev_ver.is_dir());
            assert!(fx.current_ver.is_dir());

            // Second pass within 1h is throttled cleanly without sleeping.
            let stale_again = paths.root.join("cargo-target/zccache/rust-lint-2");
            std::fs::create_dir_all(stale_again.join("debug")).expect("cargo target 2");
            std::fs::write(
                stale_again.join("CACHEDIR.TAG"),
                b"Signature: 8a477f597d28d172",
            )
            .expect("tag");
            std::fs::write(stale_again.join("debug/a.rlib"), b"1234").expect("artifact");
            age_tree_at(&stale_again, t0 - 5 * day);

            let throttled = run_once(
                &context,
                MaintenanceKind::Pressure,
                t0 + Duration::from_secs(10 * 60),
            )
            .await;
            assert_eq!(throttled.cargo_targets, ComponentOutcome::default());
            assert!(stale_again.is_dir(), "throttled pass must not run yet");

            // Once 1h has elapsed, build-safe GC runs again even while build lease is still held.
            let due_again = run_once(
                &context,
                MaintenanceKind::Pressure,
                t0 + BUILD_SAFE_GC_INTERVAL,
            )
            .await;
            assert_eq!(due_again.cargo_targets.items_removed, 1, "{due_again:?}");
            assert!(!stale_again.exists());

            drop(build);
            drop(context);
            if let Ok(service) = Arc::try_unwrap(service) {
                service
                    .shutdown(zccache::embedded::ShutdownMode::Graceful)
                    .await
                    .expect("shutdown");
            }
        });
    }

    /// RED -> GREEN for soldr#5768 (T6-5): `history_gc` enforces the byte cap
    /// on published (`.complete-v2`) archives during `build_active`, while
    /// leaving in-progress `.publishing-v2` archives untouched.
    #[test]
    fn run_once_enforces_history_cap_on_published_archives_during_build_active() {
        let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("owned"));
            std::fs::create_dir_all(&paths.root).expect("root");
            let day = Duration::from_secs(24 * 60 * 60);
            let t0 = UNIX_EPOCH + 200 * day;
            let t0_ms = t0.duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;

            let builds_db = crate::cache_lib::builds_db(&paths);
            let history_root = crate::daemon::history_gc::history_root(&paths);
            // Seed 6 published archives (~16 KiB each = ~96 KiB) plus 1 active
            // `.publishing-v2` archive that must never be evicted.
            let payload = vec![b'h'; 16 * 1024];
            for id in 1..=6_u64 {
                let dir = history_root.join(id.to_string());
                std::fs::create_dir_all(&dir).expect("archive dir");
                std::fs::write(dir.join("compile_journal.jsonl"), &payload).expect("payload");
                crate::daemon::history_gc::mark_history_complete(&dir).expect("mark complete");
                crate::daemon::db::upsert_build(
                    &builds_db,
                    &crate::daemon::protocol::BuildRecord {
                        session_id: id,
                        repo_root: "/repo".into(),
                        started_at_ms: t0_ms - (10 - id as i64) * 60_000,
                        ended_at_ms: Some(t0_ms - (10 - id as i64) * 60_000 + 5_000),
                        exit_code: Some(0),
                        total_wall_ms: Some(5_000),
                        crate_count: 1,
                        slowest_crate_us: None,
                        slowest_crate_name: None,
                        cache_summary: None,
                        log_paths: None,
                        miss_reasons: Vec::new(),
                    },
                )
                .expect("seed build row");
            }
            let active_dir = history_root.join("999");
            std::fs::create_dir_all(&active_dir).expect("active dir");
            std::fs::write(active_dir.join("compile_journal.jsonl"), &payload).expect("active");
            crate::daemon::history_gc::mark_history_publishing(&active_dir)
                .expect("mark publishing");

            let service = Arc::new(
                SoldrZccacheService::start(&paths)
                    .await
                    .expect("start embedded zccache service"),
            );
            let context = MaintenanceContext {
                paths: paths.clone(),
                db_path: builds_db,
                compile_service: Arc::clone(&service),
                shutdown: Arc::new(ShutdownSignal::default()),
                activity: MaintenanceActivity::default(),
            };

            struct ResetOverride;
            impl Drop for ResetOverride {
                fn drop(&mut self) {
                    TEST_HISTORY_MAX_BYTES_OVERRIDE.store(0, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Cap to 40 KiB so oldest published archives must be pruned while
            // keeping the newest published archive(s) and the active publishing dir.
            TEST_HISTORY_MAX_BYTES_OVERRIDE.store(40 * 1024, std::sync::atomic::Ordering::Relaxed);
            let _reset = ResetOverride;

            let build = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 14)
                .expect("build lease");
            let deferred = run_once(&context, MaintenanceKind::Pressure, t0).await;
            assert_eq!(deferred.deferred_reason.as_deref(), Some("build_active"));
            assert_eq!(deferred.history.error, None, "{deferred:?}");
            assert!(
                deferred.history.items_removed >= 4,
                "oldest published archives must be evicted under build_active: {:?}",
                deferred.history
            );
            assert!(
                deferred.history.bytes_reclaimed >= 4 * 16 * 1024,
                "{:?}",
                deferred.history
            );
            assert!(
                !history_root.join("1").exists(),
                "oldest published archive must be removed"
            );
            assert!(
                history_root.join("6").is_dir(),
                "newest published archive must be retained"
            );
            assert!(
                active_dir.is_dir(),
                "in-progress .publishing archive must never be evicted"
            );

            drop(build);
            drop(context);
            if let Ok(service) = Arc::try_unwrap(service) {
                service
                    .shutdown(zccache::embedded::ShutdownMode::Graceful)
                    .await
                    .expect("shutdown");
            }
        });
    }
}

#[cfg(test)]
mod shim_images_tests {
    use super::*;
    use kernal_api::fs::{set_file_mtime, FileTime};

    /// Each distinct soldr binary leaves a shim image behind. Maintenance
    /// keeps the newest and three more.
    #[test]
    fn maintenance_prunes_old_unused_shim_images() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
        let images = paths.versioned_shims_dir().join("images");
        let now = SystemTime::now();
        let mut made = Vec::new();
        for age_days in 10..20_u64 {
            let image = images.join(format!("{age_days:064x}"));
            std::fs::create_dir_all(&image).unwrap();
            std::fs::write(image.join("zccache-soldr"), b"binary").unwrap();
            let stamp =
                FileTime::from_system_time(now - Duration::from_secs(age_days * 24 * 60 * 60));
            set_file_mtime(&image.join("zccache-soldr"), stamp).unwrap();
            set_file_mtime(&image, stamp).unwrap();
            made.push(image);
        }

        run_if_due(&paths, now, true, &[], false, &|| false);

        let left: Vec<bool> = made.iter().map(|image| image.exists()).collect();
        assert_eq!(left, [[true; 4].as_slice(), [false; 6].as_slice()].concat());
    }
}
