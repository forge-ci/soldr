//! `soldr gc status [--json]` observability surface (soldr#3978, soldr#4489
//! Spec §5).
//!
//! Surfaces:
//! - Last daemon maintenance pass (`maintenance-status-v1.json`) and last-24h
//!   `auto-gc.log` pass/deferral/reclamation summary.
//! - Active GC thresholds (`purge` defaults plus `auto_gc` config).
//! - Registered `target/` inventory, top candidates (size, idle age,
//!   eligibility / skip reason), and grouped skip-reason breakdown.
//! - Explicit warnings when registered target bytes are large while recent
//!   passes reclaimed 0 B or were deferred by `build_active`.

use crate::cache::print_json;
use crate::cache_lib::gc::{
    format_skip_reason_breakdown, scan_daemon_snapshot, GcCandidate, GcOptions, GcReport,
    GcSkipReason,
};
use crate::cache_lib::target_registry::{
    current_unix_seconds, human_age, human_size, DEFAULT_STALE_AGE_SECONDS,
    DEFAULT_STALE_SIZE_BYTES,
};
use crate::core::{AutoGcConfig, SoldrError, SoldrPaths};
use crate::daemon::maintenance::{MaintenanceKind, MaintenanceStatus};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

use super::purge::resolve_gc_dev_roots;
use super::{daemon_registry_rows, GC_JSON_SCHEMA_VERSION};

/// Rolling window for `auto-gc.log` reclamation & deferral summaries (24 h).
pub(crate) const STATUS_WINDOW_SECS: i64 = 24 * 60 * 60;

/// Default registered-target footprint (10 GiB) above which a 0-reclaimed 24 h
/// window triggers an explicit operator warning in `soldr gc status`.
pub(crate) const DEFAULT_ZERO_RECLAIM_WARN_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Maximum number of top targets shown in the top-candidates table.
const TOP_TARGETS_LIMIT: usize = 10;

/// Active GC thresholds surfaced by `soldr gc list` and `soldr gc status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GcThresholdsOutput {
    pub(crate) purge_older_than_seconds: u64,
    pub(crate) purge_older_than_human: String,
    pub(crate) purge_larger_than_bytes: u64,
    pub(crate) purge_larger_than_human: String,
    pub(crate) auto_gc_stale_target_days: u64,
    pub(crate) auto_gc_min_age_secs: u64,
    pub(crate) auto_gc_min_age_human: String,
}

impl GcThresholdsOutput {
    pub(crate) fn from_parts(
        older_than_seconds: u64,
        larger_than_bytes: u64,
        auto_gc: &AutoGcConfig,
    ) -> Self {
        Self {
            purge_older_than_seconds: older_than_seconds,
            purge_older_than_human: human_age(older_than_seconds as i64),
            purge_larger_than_bytes: larger_than_bytes,
            purge_larger_than_human: human_size(larger_than_bytes),
            auto_gc_stale_target_days: auto_gc.stale_target_days,
            auto_gc_min_age_secs: auto_gc.min_age_secs,
            auto_gc_min_age_human: human_age(auto_gc.min_age_secs as i64),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MaintenancePassKind {
    Pressure,
    Full,
}

impl std::fmt::Display for MaintenancePassKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pressure => f.write_str("pressure"),
            Self::Full => f.write_str("full"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MaintenancePassStatus {
    Ok,
    Deferred(String),
    Failed,
}

impl std::fmt::Display for MaintenancePassStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => f.write_str("ok"),
            Self::Deferred(reason) => write!(f, "deferred:{reason}"),
            Self::Failed => f.write_str("failed"),
        }
    }
}

impl Serialize for MaintenancePassStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// Summary of the most recent daemon maintenance pass from
/// `maintenance-status-v1.json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MaintenancePassSummary {
    pub(crate) kind: MaintenancePassKind,
    pub(crate) attempted_at_ms: i64,
    pub(crate) attempted_age_human: String,
    pub(crate) successful_at_ms: Option<i64>,
    pub(crate) status: MaintenancePassStatus,
    pub(crate) deferred_reason: Option<String>,
    pub(crate) consecutive_full_deferrals: u32,
    pub(crate) workspace_targets_reclaimed_bytes: u64,
    pub(crate) workspace_targets_reclaimed_human: String,
    pub(crate) total_reclaimed_bytes: u64,
    pub(crate) total_reclaimed_human: String,
    pub(crate) filesystem_free_bytes: Option<u64>,
    pub(crate) filesystem_free_percent: Option<f64>,
}

/// Outcome status of the most recent pass recorded in `auto-gc.log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AutoGcPassStatus {
    Completed,
    Run,
    Deferred(Option<String>),
}

impl AutoGcPassStatus {
    pub(crate) fn as_display_string(&self) -> String {
        match self {
            Self::Completed => "completed".to_string(),
            Self::Run => "run".to_string(),
            Self::Deferred(Some(reason)) => format!("deferred:{reason}"),
            Self::Deferred(None) => "deferred".to_string(),
        }
    }
}

impl std::fmt::Display for AutoGcPassStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => f.write_str("completed"),
            Self::Run => f.write_str("run"),
            Self::Deferred(Some(reason)) => write!(f, "deferred:{reason}"),
            Self::Deferred(None) => f.write_str("deferred"),
        }
    }
}

impl Serialize for AutoGcPassStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_display_string())
    }
}

/// Summary of the last 24 h of `~/.soldr/logs/auto-gc.log`.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct AutoGcLogSummary {
    pub(crate) log_present: bool,
    pub(crate) passes_24h: usize,
    pub(crate) deferred_24h: usize,
    pub(crate) deferred_build_active_24h: usize,
    pub(crate) bytes_reclaimed_24h: u64,
    pub(crate) bytes_reclaimed_24h_human: String,
    pub(crate) last_pass_unix: Option<i64>,
    pub(crate) last_pass_age_human: Option<String>,
    pub(crate) last_pass_status: Option<AutoGcPassStatus>,
    pub(crate) last_deferred_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GcTargetStatus {
    Eligible,
    Skipped(GcSkipReason),
}

impl std::fmt::Display for GcTargetStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Eligible => f.write_str("eligible"),
            Self::Skipped(reason) => write!(f, "skipped:{}", reason.as_str()),
        }
    }
}

impl Serialize for GcTargetStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// One registered target entry rendered in `soldr gc status`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GcStatusTargetOutput {
    pub(crate) path: String,
    pub(crate) size_bytes: u64,
    pub(crate) size_human: String,
    pub(crate) age_seconds: i64,
    pub(crate) age_human: String,
    pub(crate) in_worktree: bool,
    pub(crate) eligible: bool,
    pub(crate) status: GcTargetStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skip_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// Structured output for `soldr gc status --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct GcStatusOutput {
    pub(crate) schema_version: u32,
    pub(crate) command: &'static str,
    pub(crate) mode: super::GcOutputMode,
    pub(crate) registry_path: String,
    pub(crate) thresholds: GcThresholdsOutput,
    pub(crate) last_maintenance_pass: Option<MaintenancePassSummary>,
    pub(crate) auto_gc_log: AutoGcLogSummary,
    pub(crate) reclaimed_24h_bytes: u64,
    pub(crate) reclaimed_24h_human: String,
    pub(crate) registered_count: usize,
    pub(crate) missing_count: usize,
    pub(crate) total_registered_bytes: u64,
    pub(crate) total_registered_human: String,
    pub(crate) eligible_count: usize,
    pub(crate) total_reclaimable_bytes: u64,
    pub(crate) total_reclaimable_human: String,
    pub(crate) skipped_count: usize,
    pub(crate) skip_reasons: BTreeMap<String, usize>,
    pub(crate) top_candidates: Vec<GcStatusTargetOutput>,
    pub(crate) skipped: Vec<GcStatusTargetOutput>,
    pub(crate) warnings: Vec<String>,
}

/// Entry point for `soldr gc status [--json]`.
pub(crate) fn run_gc_status_command(json: bool) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let config = paths.load_config().unwrap_or_default();
    let dev_roots = resolve_gc_dev_roots(&paths)?;
    let db_path = crate::cache_lib::targets_db_path(&paths);
    let now_unix = current_unix_seconds()
        .map_err(|e| SoldrError::Other(format!("gc status clock error: {e}")))?;

    // Purely observational: partition live vs missing without mutating the registry.
    let rows = daemon_registry_rows(&paths)?;
    let (live, missing): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.path.exists());
    let options = GcOptions {
        older_than_seconds: DEFAULT_STALE_AGE_SECONDS,
        larger_than_bytes: DEFAULT_STALE_SIZE_BYTES,
        dev_roots,
        dry_run: true,
    };
    let report = scan_daemon_snapshot(live, missing.len(), &options)
        .map_err(|e| SoldrError::Other(format!("gc status scan failed: {e}")))?;

    let maintenance = crate::daemon::maintenance::read_status(&paths);
    let log_path = crate::cache_lib::auto_gc_log_path(&paths);
    let log_contents = std::fs::read_to_string(&log_path).ok();
    let auto_gc_log = match log_contents.as_deref() {
        Some(text) => summarize_auto_gc_log(text, now_unix, STATUS_WINDOW_SECS),
        None => AutoGcLogSummary {
            log_present: false,
            bytes_reclaimed_24h_human: human_size(0),
            ..AutoGcLogSummary::default()
        },
    };
    let thresholds = GcThresholdsOutput::from_parts(
        options.older_than_seconds,
        options.larger_than_bytes,
        &config.auto_gc,
    );
    let output = build_gc_status(
        &db_path,
        now_unix,
        thresholds,
        &report,
        maintenance.as_ref(),
        auto_gc_log,
        DEFAULT_ZERO_RECLAIM_WARN_BYTES,
    );

    if json {
        print_json(&output)?;
    } else {
        print!("{}", render_gc_status_human(&output));
    }
    Ok(())
}

/// Parse `~/.soldr/logs/auto-gc.log` into a 24 h summary of passes, deferrals,
/// and reclaimed bytes.
pub(crate) fn summarize_auto_gc_log(
    contents: &str,
    now_unix: i64,
    window_secs: i64,
) -> AutoGcLogSummary {
    let cutoff = now_unix.saturating_sub(window_secs);
    let mut summary = AutoGcLogSummary {
        log_present: true,
        ..AutoGcLogSummary::default()
    };
    let mut saw_run_line = false;
    let mut stale_pass_lines = 0usize;

    for raw_line in contents.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((ts_str, payload)) = trimmed.split_once(' ') else {
            continue;
        };
        let Ok(ts) = ts_str.parse::<i64>() else {
            continue;
        };
        let in_window = ts >= cutoff && ts <= now_unix.saturating_add(60);

        if payload.starts_with("auto-gc status=deferred") {
            let reason = extract_kv(payload, "reason").map(ToOwned::to_owned);
            update_last_pass(
                &mut summary,
                ts,
                now_unix,
                AutoGcPassStatus::Deferred(reason.clone()),
                reason.clone(),
            );
            if in_window {
                summary.deferred_24h += 1;
                if reason.as_deref() == Some("build_active") {
                    summary.deferred_build_active_24h += 1;
                }
            }
            continue;
        }

        if payload.starts_with("auto-gc status=run") {
            update_last_pass(&mut summary, ts, now_unix, AutoGcPassStatus::Run, None);
            if in_window {
                saw_run_line = true;
                summary.passes_24h += 1;
            }
            continue;
        }

        if payload.starts_with("auto-gc done") {
            update_last_pass(
                &mut summary,
                ts,
                now_unix,
                AutoGcPassStatus::Completed,
                None,
            );
            continue;
        }

        if payload.starts_with("auto-gc stale-targets") {
            if in_window {
                stale_pass_lines += 1;
            }
            if summary.last_pass_unix.is_none_or(|prev| ts >= prev) {
                update_last_pass(
                    &mut summary,
                    ts,
                    now_unix,
                    AutoGcPassStatus::Completed,
                    None,
                );
            }
        }

        if in_window {
            for key in ["reclaimed_bytes", "bytes_reclaimed", "bytes_freed"] {
                if let Some(bytes) = extract_kv(payload, key).and_then(|v| v.parse::<u64>().ok()) {
                    summary.bytes_reclaimed_24h = summary.bytes_reclaimed_24h.saturating_add(bytes);
                }
            }
        }
    }

    if !saw_run_line {
        summary.passes_24h = stale_pass_lines;
    }
    summary.bytes_reclaimed_24h_human = human_size(summary.bytes_reclaimed_24h);
    summary
}

fn update_last_pass(
    summary: &mut AutoGcLogSummary,
    ts: i64,
    now_unix: i64,
    status: AutoGcPassStatus,
    deferred_reason: Option<String>,
) {
    if summary.last_pass_unix.is_none_or(|prev| ts >= prev) {
        summary.last_pass_unix = Some(ts);
        summary.last_pass_age_human = Some(human_age(now_unix.saturating_sub(ts)));
        summary.last_pass_status = Some(status);
        summary.last_deferred_reason = deferred_reason;
    }
}

fn extract_kv<'a>(payload: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    payload
        .split_whitespace()
        .find_map(|token| token.strip_prefix(&prefix))
}

/// Convert a persisted daemon [`MaintenanceStatus`] into a concise summary.
pub(crate) fn summarize_maintenance_status(
    status: &MaintenanceStatus,
    now_unix: i64,
) -> MaintenancePassSummary {
    let attempted_unix = status.attempted_at_ms / 1000;
    let attempted_age = now_unix.saturating_sub(attempted_unix);
    let mut total_reclaimed: u64 = [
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
    ]
    .iter()
    .map(|component| component.bytes_reclaimed)
    .fold(0u64, u64::saturating_add);
    if let Some(zccache) = status.zccache.as_ref() {
        total_reclaimed = total_reclaimed.saturating_add(zccache.bytes_reclaimed);
    }

    let status_label = if status.successful_at_ms.is_some() {
        MaintenancePassStatus::Ok
    } else if let Some(reason) = status.deferred_reason.as_deref() {
        MaintenancePassStatus::Deferred(reason.to_string())
    } else {
        MaintenancePassStatus::Failed
    };

    MaintenancePassSummary {
        kind: match status.kind {
            MaintenanceKind::Pressure => MaintenancePassKind::Pressure,
            MaintenanceKind::Full => MaintenancePassKind::Full,
        },
        attempted_at_ms: status.attempted_at_ms,
        attempted_age_human: human_age(attempted_age),
        successful_at_ms: status.successful_at_ms,
        status: status_label,
        deferred_reason: status.deferred_reason.clone(),
        consecutive_full_deferrals: status.consecutive_full_deferrals,
        workspace_targets_reclaimed_bytes: status.workspace_targets.bytes_reclaimed,
        workspace_targets_reclaimed_human: human_size(status.workspace_targets.bytes_reclaimed),
        total_reclaimed_bytes: total_reclaimed,
        total_reclaimed_human: human_size(total_reclaimed),
        filesystem_free_bytes: status.filesystem_free_bytes,
        filesystem_free_percent: status.filesystem_free_percent,
    }
}

fn target_to_status_output(cand: &GcCandidate) -> GcStatusTargetOutput {
    let skip_reason_typed = if cand.eligible {
        None
    } else {
        Some(cand.skip_reason.unwrap_or(GcSkipReason::Unknown))
    };
    let status = match skip_reason_typed {
        None => GcTargetStatus::Eligible,
        Some(code) => GcTargetStatus::Skipped(code),
    };
    let skip_reason = skip_reason_typed.map(GcSkipReason::as_str);
    GcStatusTargetOutput {
        path: cand.path.display().to_string(),
        size_bytes: cand.size_bytes,
        size_human: human_size(cand.size_bytes),
        age_seconds: cand.age_seconds,
        age_human: human_age(cand.age_seconds),
        in_worktree: cand.in_worktree,
        eligible: cand.eligible,
        status,
        skip_reason,
        reason: cand.reason.clone(),
    }
}

/// Assemble the full [`GcStatusOutput`] from pure inputs (tested directly).
pub(crate) fn build_gc_status(
    db_path: &Path,
    now_unix: i64,
    thresholds: GcThresholdsOutput,
    report: &GcReport,
    maintenance: Option<&MaintenanceStatus>,
    auto_gc_log: AutoGcLogSummary,
    warn_threshold_bytes: u64,
) -> GcStatusOutput {
    let last_maintenance_pass = maintenance.map(|s| summarize_maintenance_status(s, now_unix));

    let maintenance_reclaimed_24h = last_maintenance_pass
        .as_ref()
        .filter(|pass| {
            pass.successful_at_ms
                .is_some_and(|ms| now_unix.saturating_sub(ms / 1000) <= STATUS_WINDOW_SECS)
        })
        .map_or(0, |pass| pass.total_reclaimed_bytes);
    let reclaimed_24h_bytes = auto_gc_log
        .bytes_reclaimed_24h
        .saturating_add(maintenance_reclaimed_24h);

    let total_reclaimable_bytes: u64 = report.candidates.iter().map(|c| c.size_bytes).sum();
    let total_skipped_bytes: u64 = report.skipped.iter().map(|c| c.size_bytes).sum();
    let total_registered_bytes = total_reclaimable_bytes.saturating_add(total_skipped_bytes);
    let registered_count = report.candidates.len() + report.skipped.len();

    let mut all_targets: Vec<GcStatusTargetOutput> = report
        .candidates
        .iter()
        .chain(report.skipped.iter())
        .map(target_to_status_output)
        .collect();
    all_targets.sort_by(|a, b| {
        b.size_bytes
            .cmp(&a.size_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    let top_candidates: Vec<GcStatusTargetOutput> =
        all_targets.into_iter().take(TOP_TARGETS_LIMIT).collect();
    let skipped: Vec<GcStatusTargetOutput> =
        report.skipped.iter().map(target_to_status_output).collect();
    let skip_reasons = report.skip_reason_counts_map();
    let skip_breakdown = format_skip_reason_breakdown(&report.skip_reason_counts());

    let mut warnings = Vec::new();
    let maintenance_deferred_build_active = last_maintenance_pass
        .as_ref()
        .is_some_and(|p| p.deferred_reason.as_deref() == Some("build_active"));
    let log_deferred_build_active = auto_gc_log.deferred_build_active_24h > 0;
    let deferred_by_build_active = maintenance_deferred_build_active || log_deferred_build_active;

    if deferred_by_build_active && reclaimed_24h_bytes == 0 && total_registered_bytes > 0 {
        let mut details = Vec::new();
        if maintenance_deferred_build_active {
            details.push("daemon maintenance deferred: build_active".to_string());
        }
        if log_deferred_build_active {
            details.push(format!(
                "{} auto-gc deferral(s) due to build_active in the last 24h",
                auto_gc_log.deferred_build_active_24h
            ));
        }
        warnings.push(format!(
            "registered target/ dirs hold {} while GC reclaimed 0 B in the last 24h ({}); run `soldr gc purge` or inspect active build leases",
            human_size(total_registered_bytes),
            details.join("; "),
        ));
    } else if total_registered_bytes >= warn_threshold_bytes
        && reclaimed_24h_bytes == 0
        && (auto_gc_log.passes_24h > 0
            || auto_gc_log.deferred_24h > 0
            || last_maintenance_pass.is_some())
    {
        let reason_note = if skip_breakdown.is_empty() {
            "no skipped targets recorded".to_string()
        } else {
            format!("skipped: {skip_breakdown}")
        };
        warnings.push(format!(
            "registered target/ dirs hold {} while recent GC passes reclaimed 0 B in the last 24h ({reason_note}); run `soldr gc list` or `soldr gc purge`",
            human_size(total_registered_bytes),
        ));
    }

    GcStatusOutput {
        schema_version: GC_JSON_SCHEMA_VERSION,
        command: "gc",
        mode: super::GcOutputMode::Status,
        registry_path: db_path.display().to_string(),
        thresholds,
        last_maintenance_pass,
        auto_gc_log,
        reclaimed_24h_bytes,
        reclaimed_24h_human: human_size(reclaimed_24h_bytes),
        registered_count,
        missing_count: report.dropped_missing,
        total_registered_bytes,
        total_registered_human: human_size(total_registered_bytes),
        eligible_count: report.candidates.len(),
        total_reclaimable_bytes,
        total_reclaimable_human: human_size(total_reclaimable_bytes),
        skipped_count: report.skipped.len(),
        skip_reasons,
        top_candidates,
        skipped,
        warnings,
    }
}

/// Render [`GcStatusOutput`] for human operators.
pub(crate) fn render_gc_status_human(out: &GcStatusOutput) -> String {
    use std::fmt::Write as _;
    let mut buf = String::new();
    let _ = writeln!(buf, "soldr gc status: registry: {}", out.registry_path);
    let _ = writeln!(
        buf,
        "soldr gc status: thresholds: purge_older_than={} purge_larger_than={} auto_gc_stale_target_days={} auto_gc_min_age={}",
        out.thresholds.purge_older_than_human,
        out.thresholds.purge_larger_than_human,
        out.thresholds.auto_gc_stale_target_days,
        out.thresholds.auto_gc_min_age_human,
    );

    match out.last_maintenance_pass.as_ref() {
        Some(pass) => {
            let _ = writeln!(
                buf,
                "soldr gc status: last daemon pass: {} ago kind={} status={} reclaimed={} (workspace_targets={})",
                pass.attempted_age_human,
                pass.kind,
                pass.status,
                pass.total_reclaimed_human,
                pass.workspace_targets_reclaimed_human,
            );
        }
        None => {
            let _ = writeln!(
                buf,
                "soldr gc status: last daemon pass: none recorded (maintenance-status-v1.json absent)"
            );
        }
    }

    if out.auto_gc_log.log_present {
        let last_desc = match (
            out.auto_gc_log.last_pass_age_human.as_deref(),
            out.auto_gc_log.last_pass_status.as_ref(),
        ) {
            (Some(age), Some(status)) => format!("{age} ago ({status})"),
            _ => "none".to_string(),
        };
        let _ = writeln!(
            buf,
            "soldr gc status: last 24h auto-gc: passes={} deferred={} (build_active={}) reclaimed={} last={last_desc}",
            out.auto_gc_log.passes_24h,
            out.auto_gc_log.deferred_24h,
            out.auto_gc_log.deferred_build_active_24h,
            out.reclaimed_24h_human,
        );
    } else {
        let _ = writeln!(
            buf,
            "soldr gc status: last 24h auto-gc: no auto-gc.log recorded (reclaimed={})",
            out.reclaimed_24h_human,
        );
    }

    let skip_summary = if out.skip_reasons.is_empty() {
        format!("{} skipped", out.skipped_count)
    } else {
        let mut pairs: Vec<(&String, &usize)> = out.skip_reasons.iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let detail = pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{} skipped ({detail})", out.skipped_count)
    };
    let _ = writeln!(
        buf,
        "soldr gc status: targets: {} registered ({}), {} eligible ({} reclaimable), {skip_summary}, {} missing",
        out.registered_count,
        out.total_registered_human,
        out.eligible_count,
        out.total_reclaimable_human,
        out.missing_count,
    );

    append_status_target_lists(&mut buf, out);

    for warning in &out.warnings {
        let _ = writeln!(buf, "WARNING: {warning}");
    }

    buf
}

fn append_status_target_lists(buf: &mut String, out: &GcStatusOutput) {
    use std::fmt::Write as _;
    if !out.top_candidates.is_empty() {
        let _ = writeln!(buf, "soldr gc status: top registered targets:");
        for target in &out.top_candidates {
            let reason_suffix = target
                .reason
                .as_deref()
                .map(|r| format!("  ({r})"))
                .unwrap_or_default();
            let _ = writeln!(
                buf,
                "  {}  size={}  idle_age={}  status={}{}",
                target.path, target.size_human, target.age_human, target.status, reason_suffix,
            );
        }
    }

    if !out.skipped.is_empty() {
        let _ = writeln!(buf, "soldr gc status: skipped targets:");
        for target in &out.skipped {
            let reason_suffix = target
                .reason
                .as_deref()
                .map(|r| format!("  ({r})"))
                .unwrap_or_default();
            let _ = writeln!(
                buf,
                "  {}  size={}  idle_age={}  reason={}{}",
                target.path,
                target.size_human,
                target.age_human,
                target.skip_reason.unwrap_or("unknown"),
                reason_suffix,
            );
        }
    }
}

/// Log one structured line per target per pass to `auto-gc.log`
/// (soldr#4489 Spec §5: `pruned|removed|skipped:<reason>`, bytes, idle age).
pub(super) fn log_target_pass_outcome(
    log_path: &Path,
    target: &Path,
    action: &str,
    bytes: u64,
    idle_age_seconds: i64,
) {
    let _ = super::auto::append_auto_gc_log_line(
        log_path,
        &format!(
            "auto-gc target={} action={action} bytes={bytes} idle_age={}",
            target.display(),
            human_age(idle_age_seconds),
        ),
    );
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
