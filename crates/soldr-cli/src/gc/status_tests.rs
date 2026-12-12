//! Unit tests for [`super`] (`soldr gc status` and auto-gc log parsing).

use super::*;
use crate::daemon::maintenance::ComponentOutcome;
use crate::zccache_embedded::EmbeddedDiskPolicy;
use std::path::PathBuf;

fn sample_maintenance_status(
    now_unix: i64,
    deferred_reason: Option<&str>,
    workspace_reclaimed: u64,
) -> MaintenanceStatus {
    let attempted_ms = (now_unix - 120) * 1000;
    MaintenanceStatus {
        schema_version: 2,
        owning_root: "/home/dev/.soldr".to_string(),
        daemon_identity: "soldr:test".to_string(),
        embedded_cache_root: "/home/dev/.soldr/cache/zccache".to_string(),
        disk_policy: EmbeddedDiskPolicy {
            source: "default".to_string(),
            max_cache_bytes: Some(25 * 1024 * 1024 * 1024),
            max_cache_percent: None,
        },
        attempted_at_ms: attempted_ms,
        successful_at_ms: deferred_reason.is_none().then_some(attempted_ms),
        last_full_at_ms: None,
        kind: MaintenanceKind::Pressure,
        deferred_reason: deferred_reason.map(ToOwned::to_owned),
        filesystem_capacity_bytes: Some(1_000_000_000_000),
        filesystem_free_bytes: Some(150_000_000_000),
        filesystem_free_percent: Some(15.0),
        zccache: None,
        zccache_error: None,
        zccache_measured_at_ms: None,
        cook: ComponentOutcome::default(),
        history: ComponentOutcome::default(),
        pep517_targets: ComponentOutcome::default(),
        pep517_wheels: ComponentOutcome::default(),
        trash: ComponentOutcome::default(),
        cargo_targets: ComponentOutcome::default(),
        dylint_libraries: ComponentOutcome::default(),
        retired_versions: ComponentOutcome::default(),
        workspace_targets: ComponentOutcome {
            items_removed: u64::from(workspace_reclaimed > 0),
            bytes_reclaimed: workspace_reclaimed,
            error: None,
        },
        daemon_events: ComponentOutcome::default(),
        verdicts: ComponentOutcome::default(),
        legacy_zccache: ComponentOutcome::default(),
        toolchain_store: ComponentOutcome::default(),
        dylint_libraries: ComponentOutcome::default(),
        cargo_targets: ComponentOutcome::default(),
        retired_versions: ComponentOutcome::default(),
        retired_store_bytes: None,
        retired_store_count: None,
        consecutive_full_deferrals: u32::from(deferred_reason.is_some()),
    }
}

fn sample_candidate(
    path: &str,
    size_bytes: u64,
    age_seconds: i64,
    skip_reason: Option<GcSkipReason>,
    reason: Option<&str>,
) -> GcCandidate {
    GcCandidate {
        path: PathBuf::from(path),
        size_bytes,
        age_seconds,
        eligible: skip_reason.is_none(),
        skip_reason,
        reason: reason.map(ToOwned::to_owned),
        in_worktree: false,
    }
}

#[test]
fn summarize_auto_gc_log_counts_only_last_24h_passes_deferrals_and_reclaimed_bytes() {
    let now: i64 = 1_800_000_000;
    let old = now - 30 * 3600;
    let recent = now - 3600;
    let log = format!(
        "\
{old} auto-gc status=run stage=start
{old} auto-gc stale-targets days=14 reclaimed_bytes=999999 candidates=1 skipped=0
{recent} auto-gc status=deferred reason=build_active stage=preamble
{} auto-gc status=run stage=start
{} tier=2 volume=dev reclaimed_bytes=1024 free_gib=25.00
{} cook-gc protected=0 time_evicted=1 size_evicted=0 quarantine_evicted=0 bytes_freed=2048 errors=0
{} auto-gc done elapsed_ms=42 volumes=1
",
        recent + 60,
        recent + 61,
        recent + 62,
        recent + 63,
    );

    let summary = summarize_auto_gc_log(&log, now, STATUS_WINDOW_SECS);
    assert!(summary.log_present);
    assert_eq!(summary.passes_24h, 1);
    assert_eq!(summary.deferred_24h, 1);
    assert_eq!(summary.deferred_build_active_24h, 1);
    assert_eq!(summary.bytes_reclaimed_24h, 3072);
    assert_eq!(summary.last_pass_unix, Some(recent + 63));
    assert_eq!(summary.last_pass_status.as_deref(), Some("completed"));
}

#[test]
fn gc_status_warns_when_deferred_by_build_active_with_zero_reclaimed() {
    let now: i64 = 1_800_000_000;
    let report = GcReport {
        candidates: vec![sample_candidate(
            "/dev/eligible/target",
            2 * 1024 * 1024 * 1024,
            15 * 86_400,
            None,
            None,
        )],
        skipped: vec![
            sample_candidate(
                "/dev/young/target",
                5 * 1024 * 1024 * 1024,
                300,
                Some(GcSkipReason::Young),
                Some("younger than threshold (0h5m < 10d0h)"),
            ),
            sample_candidate(
                "/dev/pinned/target",
                1024 * 1024 * 1024,
                20 * 86_400,
                Some(GcSkipReason::Pinned),
                Some("pinned via .soldr-gc-pin marker"),
            ),
        ],
        dropped_missing: 1,
    };
    let maint = sample_maintenance_status(now, Some("build_active"), 0);
    let log = format!(
        "{} auto-gc status=deferred reason=build_active stage=preamble\n",
        now - 300
    );
    let log_summary = summarize_auto_gc_log(&log, now, STATUS_WINDOW_SECS);
    let thresholds = GcThresholdsOutput::from_parts(
        DEFAULT_STALE_AGE_SECONDS,
        DEFAULT_STALE_SIZE_BYTES,
        &AutoGcConfig::default(),
    );

    let status = build_gc_status(
        Path::new("/home/dev/.soldr/state.sqlite3"),
        now,
        thresholds,
        &report,
        Some(&maint),
        log_summary,
        DEFAULT_ZERO_RECLAIM_WARN_BYTES,
    );

    assert_eq!(status.registered_count, 3);
    assert_eq!(status.eligible_count, 1);
    assert_eq!(status.skipped_count, 2);
    assert_eq!(status.missing_count, 1);
    assert_eq!(status.skip_reasons.get("young"), Some(&1));
    assert_eq!(status.skip_reasons.get("pinned"), Some(&1));
    assert_eq!(status.warnings.len(), 1);
    assert!(
        status.warnings[0].contains("build_active"),
        "expected build_active warning, got {:?}",
        status.warnings
    );

    let human = render_gc_status_human(&status);
    assert!(human.contains("status=deferred:build_active"), "{human}");
    assert!(human.contains("2 skipped (pinned=1, young=1)"), "{human}");
    assert!(human.contains("1 missing"), "{human}");
    assert!(human.contains("/dev/young/target"), "{human}");
    assert!(human.contains("reason=young"), "{human}");
    assert!(human.contains("reason=pinned"), "{human}");
    assert!(human.contains("WARNING:"), "{human}");

    let json = serde_json::to_value(&status).expect("serialize status JSON");
    assert_eq!(json["mode"], "status");
    assert_eq!(json["skip_reasons"]["young"], 1);
    assert_eq!(json["skip_reasons"]["pinned"], 1);
    assert_eq!(json["warnings"].as_array().unwrap().len(), 1);
}

#[test]
fn gc_status_warns_when_large_targets_persist_with_zero_reclaimed_passes() {
    let now: i64 = 1_800_000_000;
    let report = GcReport {
        candidates: Vec::new(),
        skipped: vec![sample_candidate(
            "/dev/huge-young/target",
            20 * 1024 * 1024 * 1024,
            120,
            Some(GcSkipReason::Young),
            Some("younger than threshold (0h2m < 10d0h)"),
        )],
        dropped_missing: 0,
    };
    let maint = sample_maintenance_status(now, None, 0);
    let log = format!(
        "{} auto-gc status=run stage=start\n{} auto-gc stale-targets days=14 reclaimed_bytes=0 candidates=0 skipped=1\n",
        now - 600,
        now - 599
    );
    let log_summary = summarize_auto_gc_log(&log, now, STATUS_WINDOW_SECS);
    let thresholds = GcThresholdsOutput::from_parts(
        DEFAULT_STALE_AGE_SECONDS,
        DEFAULT_STALE_SIZE_BYTES,
        &AutoGcConfig::default(),
    );

    let status = build_gc_status(
        Path::new("/home/dev/.soldr/state.sqlite3"),
        now,
        thresholds,
        &report,
        Some(&maint),
        log_summary,
        DEFAULT_ZERO_RECLAIM_WARN_BYTES,
    );

    assert_eq!(status.warnings.len(), 1);
    assert!(
        status.warnings[0].contains("reclaimed 0 B"),
        "{:?}",
        status.warnings
    );
    assert!(
        status.warnings[0].contains("young=1"),
        "{:?}",
        status.warnings
    );

    // When a pass actually reclaimed bytes, no warning should fire.
    let maint_reclaimed = sample_maintenance_status(now, None, 1024 * 1024);
    let clean = build_gc_status(
        Path::new("/home/dev/.soldr/state.sqlite3"),
        now,
        status.thresholds,
        &report,
        Some(&maint_reclaimed),
        status.auto_gc_log,
        DEFAULT_ZERO_RECLAIM_WARN_BYTES,
    );
    assert!(
        clean.warnings.is_empty(),
        "unexpected warnings when bytes were reclaimed: {:?}",
        clean.warnings
    );
}
