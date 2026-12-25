//! `soldr session start/end`, `soldr cache shutdown`, and `soldr cache flush` —
//! lifecycle commands for soldr-daemon's embedded zccache service and its
//! per-session journal.

use crate::core::{SoldrError, SoldrPaths};
use crate::daemon::protocol::{CacheFlushInfo, CompileStatsInfo};
use crate::zccache::{managed_zccache_cache_dir, session_cache_dir};
use crate::JSON_SCHEMA_VERSION;
use serde::Serialize;

#[derive(Serialize)]
struct SessionStartOutput {
    schema_version: u32,
    command: &'static str,
    session_id: String,
    log_path: String,
    journal_path: String,
    stats_path: String,
    cache_dir: String,
    /// True when the caller already had a session in
    /// `ZCCACHE_SESSION_ID` and we did not contact the daemon. soldr#379
    /// requires session-start be idempotent for the calling process.
    reused: bool,
}

#[derive(Serialize)]
struct SessionEndOutput {
    schema_version: u32,
    command: &'static str,
    session_id: String,
    /// Embedded compile-counter delta since session start. `null` when the
    /// session was already gone (a second session-end is a no-op per the
    /// soldr#379 idempotency contract).
    stats: Option<serde_json::Value>,
    /// True when this call was a no-op because the named session had
    /// already been finalized.
    already_ended: bool,
    /// True when the caller passed `--clear` and journal/log/stats
    /// files were removed from disk.
    cleared: bool,
}

#[derive(Serialize)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
struct CacheShutdownOutput {
    schema_version: u32,
    command: &'static str,
    cache_dir: String,
    /// The session that was finalized (if any) before stopping the
    /// daemon.
    session_id: Option<String>,
    /// Whether a verified PID or a successful IPC reply proved a daemon was
    /// running when this command started.
    daemon_was_running: bool,
    /// Structured result of the explicit pre-shutdown cache checkpoint.
    flush: Option<CacheFlushInfo>,
    /// Whether the daemon acknowledged the wire Shutdown request.
    shutdown_requested: bool,
    /// Whether the acknowledged daemon generation or a signal-safe,
    /// verified-PID compatibility fallback was observed to stop. False when
    /// it was already absent.
    daemon_stopped: bool,
    /// Whether the daemon process was observed to have actually exited
    /// after the Soldr wire shutdown request (the acknowledgement can
    /// precede process exit, so Soldr observes the exact responder generation).
    /// `false` when the daemon was never running, when polling was
    /// disabled with `--no-wait`, or when polling timed out.
    daemon_exited: bool,
    /// Where session logs were archived to, if `--archive-logs` was
    /// supplied.
    archive_dir: Option<String>,
    /// Diagnostic notes for the human-facing print path.
    notes: Vec<String>,
}

#[derive(Serialize)]
struct CacheFlushOutput {
    schema_version: u32,
    command: &'static str,
    cache_dir: String,
    /// True only when every embedded checkpoint phase completed.
    flushed: bool,
    /// Structured embedded-cache persistence report.
    stats: Option<CacheFlushInfo>,
    /// Diagnostic notes for the human-facing print path.
    notes: Vec<String>,
}

pub(crate) async fn run_session_start_command(
    id: Option<String>,
    log: Option<std::path::PathBuf>,
    journal: Option<std::path::PathBuf>,
    json: bool,
) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let zccache_dir = session_cache_dir(&paths)?;
    std::fs::create_dir_all(&zccache_dir)?;
    std::fs::create_dir_all(zccache_dir.join("logs"))?;

    let session_log_path = log.unwrap_or_else(|| crate::cache_lib::session_log_path(&zccache_dir));
    let journal_path =
        journal.unwrap_or_else(|| crate::cache_lib::session_journal_path(&zccache_dir));
    let session_stats_path = crate::cache_lib::session_stats_path(&zccache_dir);

    // Idempotent path: if ZCCACHE_SESSION_ID is already set and the
    // caller did not pass an explicit --id, reuse the existing session
    // without contacting the daemon. soldr#379 requires this so
    // setup-soldr can call session-start repeatedly without spawning
    // orphan sessions.
    if id.is_none() {
        if let Ok(existing) = crate::core::EnvKey::ZccacheSessionId.var() {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                validate_session_id(trimmed)?;
                let output = SessionStartOutput {
                    schema_version: JSON_SCHEMA_VERSION,
                    command: "session-start",
                    session_id: trimmed.to_string(),
                    log_path: session_log_path.display().to_string(),
                    journal_path: journal_path.display().to_string(),
                    stats_path: session_stats_path.display().to_string(),
                    cache_dir: zccache_dir.display().to_string(),
                    reused: true,
                };
                emit_session_start(&output, json)?;
                return Ok(());
            }
        }
    }

    // soldr#1368: sessions are no longer external zccache-daemon sessions.
    // Mint a local id and capture a baseline of the soldr-daemon embedded
    // zccache service's cumulative compile counters so `soldr session end`
    // can diff against it. Best-effort: if the daemon isn't up yet, record
    // a zero baseline (this session's compiles all count against it).
    let session_id = id.unwrap_or_else(mint_session_id);
    validate_session_id(&session_id)?;
    let baseline = embedded_compile_stats(&paths).unwrap_or_default();
    write_session_baseline(&zccache_dir, &session_id, &baseline)?;

    let output = SessionStartOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "session-start",
        session_id,
        log_path: session_log_path.display().to_string(),
        journal_path: journal_path.display().to_string(),
        stats_path: session_stats_path.display().to_string(),
        cache_dir: zccache_dir.display().to_string(),
        reused: false,
    };
    emit_session_start(&output, json)?;
    Ok(())
}

/// Generate a local build-session id (soldr#1368). No longer a zccache
/// daemon session id — a blake3 of (pid, monotonic nanos) suffices.
fn mint_session_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = zccache::hash::StreamHasher::new();
    hasher.update(&std::process::id().to_le_bytes());
    hasher.update(&nanos.to_le_bytes());
    hasher.finalize().to_hex()[..24].to_string()
}

/// Validate a session identifier via [`crate::core::SessionId`] before using it in any filesystem path.
fn validate_session_id(session_id: &str) -> Result<crate::core::SessionId, SoldrError> {
    crate::core::SessionId::parse(session_id).map_err(|err| SoldrError::Other(err.to_string()))
}

/// Typestate proof that live session stats were persisted before requesting
/// daemon shutdown (soldr#4615 / soldr#5136).
struct PersistedShutdownStats {
    session_id: Option<String>,
}

fn persist_shutdown_stats_before_stop(
    zccache_dir: &std::path::Path,
    env_session_id: Option<&crate::core::SessionId>,
    live_stats: Option<&CompileStatsInfo>,
    notes: &mut Vec<String>,
) -> Result<PersistedShutdownStats, SoldrError> {
    let session_id = resolve_shutdown_session_and_persist_stats(
        zccache_dir,
        env_session_id.map(crate::core::SessionId::as_str),
        live_stats,
        notes,
    )?;
    Ok(PersistedShutdownStats { session_id })
}

fn shutdown_daemon_after_stats(
    _stats: &PersistedShutdownStats,
    sock: &std::path::Path,
) -> Result<crate::daemon::protocol::ShutdownAck, crate::daemon::client::ClientError> {
    crate::daemon::client::shutdown(sock)
}

/// Query the soldr-daemon embedded zccache service for its cumulative
/// compile counters, preserving the failure reason for callers that diagnose
/// unreachable daemons (soldr#4982).
fn embedded_compile_stats_result(paths: &SoldrPaths) -> Result<CompileStatsInfo, String> {
    let sock = crate::daemon::server::server_sock_path(paths);
    crate::daemon::client::compile_stats(&sock).map_err(|err| {
        format!(
            "soldr-daemon compile_stats failed at {}: {err:?}",
            sock.display()
        )
    })
}

/// Query the soldr-daemon embedded zccache service for its cumulative
/// compile counters. `None` when the daemon is not reachable.
fn embedded_compile_stats(paths: &SoldrPaths) -> Option<CompileStatsInfo> {
    embedded_compile_stats_result(paths).ok()
}

fn session_baseline_path(
    zccache_dir: &std::path::Path,
    session_id: &str,
) -> Result<std::path::PathBuf, SoldrError> {
    validate_session_id(session_id)?;
    Ok(zccache_dir
        .join("logs")
        .join(format!("session-{session_id}.baseline.json")))
}

fn write_session_baseline(
    zccache_dir: &std::path::Path,
    session_id: &str,
    stats: &CompileStatsInfo,
) -> Result<(), SoldrError> {
    let path = session_baseline_path(zccache_dir, session_id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string(stats)
        .map_err(|e| SoldrError::Other(format!("failed to serialize session baseline: {e}")))?;
    std::fs::write(&path, json)?;
    Ok(())
}

fn read_session_baseline(
    zccache_dir: &std::path::Path,
    session_id: &str,
) -> Option<CompileStatsInfo> {
    let path = session_baseline_path(zccache_dir, session_id).ok()?;
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Daemon-wide compilation delta for the rust-plan save decision (soldr#1538).
/// Only an observed zero permits skipping a save. Concurrent builds can force
/// an extra save. Finalization consumes the baseline after this check.
pub(crate) fn compilations_since_baseline(
    zccache_dir: &std::path::Path,
    session_id: &str,
) -> Option<u64> {
    let paths = SoldrPaths::new().ok()?;
    let current = embedded_compile_stats(&paths)?;
    let baseline = read_session_baseline(zccache_dir, session_id)?;
    compilation_delta(&baseline, &current)
}

/// Return a trustworthy cumulative-counter delta. A counter that moved
/// backwards means the daemon restarted (or its state was reset) between
/// snapshots, so zero is not a valid conclusion and callers must fall back to
/// a real save.
fn compilation_delta(baseline: &CompileStatsInfo, current: &CompileStatsInfo) -> Option<u64> {
    current
        .total_compilations
        .checked_sub(baseline.total_compilations)
}

/// Capture daemon-wide counters for cache save decisions and auxiliary
/// timing deltas. The build's own hit/miss counts arrive at finalization.
pub(crate) fn capture_build_baseline(zccache_dir: &std::path::Path, session_id: &str) {
    if validate_session_id(session_id).is_err() {
        return;
    }
    let Ok(paths) = SoldrPaths::new() else {
        return;
    };
    if let Some(baseline) = embedded_compile_stats(&paths) {
        let _ = write_session_baseline(zccache_dir, session_id, &baseline);
    }
}

/// Only the session lifecycle can attribute outcomes to this invocation.
/// zccache exposes time saved and staged telemetry only daemon-wide. Keep
/// these auxiliary measurements when the interval covers just this build.
fn scoped_session_stats(
    scoped: &CompileStatsInfo,
    baseline: &CompileStatsInfo,
    current: Option<&CompileStatsInfo>,
) -> Option<serde_json::Value> {
    let mut stats = compute_session_stats(Some(&CompileStatsInfo::default()), Some(scoped))?;
    if let Some(current) = current {
        if compilation_delta(baseline, current) == Some(scoped.total_compilations) {
            let delta = compute_session_stats(Some(baseline), Some(current))?;
            stats["time_saved_ms"] = delta["time_saved_ms"].clone();
            if let Some(profile) = delta.get("phase_profile") {
                stats["phase_profile"] = profile.clone();
            }
        }
    }
    Some(stats)
}

/// Publish the latest report atomically, retaining our own copy across
/// concurrent finalization by other Cargo invocations (soldr#4966).
///
/// soldr#4982: never silently drop `last-session-stats.json` when the daemon
/// is unreachable or fails to return compile statistics — log loudly so
/// benchmark and CI consumers see why stats were not captured.
pub(crate) fn finalize_build_session_stats(
    session: &crate::build_cache_session::BuildCacheSession,
    scoped: Option<CompileStatsInfo>,
) {
    let result = finalize_build_session_stats_with(session, scoped, || {
        let paths = SoldrPaths::new().map_err(|err| format!("SoldrPaths::new failed: {err}"))?;
        embedded_compile_stats_result(&paths)
    });
    if let Ok(paths) = SoldrPaths::new() {
        record_fresh_units_in_journal(
            &crate::zccache_embedded::embedded_compile_journal_path(&paths),
            session,
        );
    }
    if let Err(reason) = result {
        kernal_api::log::tracing::warn!(
            session_id = %session.session_id,
            stats_path = %session.session_stats_path.display(),
            "{reason}"
        );
        eprintln!("soldr: warning: {reason}");
    }
}

fn finalize_build_session_stats_with(
    session: &crate::build_cache_session::BuildCacheSession,
    scoped: Option<CompileStatsInfo>,
    query_current: impl FnOnce() -> Result<CompileStatsInfo, String>,
) -> Result<(), String> {
    use std::io::Write as _;
    let (root, id) = (&session.cache_dir, &session.session_id);
    let path = session_baseline_path(root, id)
        .map_err(|err| format!("cannot resolve baseline path for session {id}: {err}"))?;
    let baseline = read_session_baseline(root, id).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    let Some(scoped) = scoped else {
        let probe = match query_current() {
            Ok(_) => "daemon reachable, but BuildSessionEnd returned no compile stats".to_string(),
            Err(err) => err,
        };
        return Err(format!(
            "last-session-stats.json not written for session {id}: {probe}"
        ));
    };
    let (current, current_warning) = match query_current() {
        Ok(stats) => (Some(stats), None),
        Err(err) => (None, Some(err)),
    };
    let Some(stats) = scoped_session_stats(&scoped, &baseline, current.as_ref()) else {
        return Err(format!(
            "last-session-stats.json not written for session {id}: failed to compute scoped stats"
        ));
    };
    let mut stats = key_session_stats(stats, id);
    if let Some(count) = session.fresh_units.get() {
        stats["fresh_units"] = serde_json::json!(count);
    }
    let json = serde_json::to_string(&stats)
        .map_err(|err| format!("failed to serialize last-session-stats.json: {err}"))?;
    let json = session.final_stats.get_or_init(|| json);
    let Some(parent) = session.session_stats_path.parent() else {
        return Err(format!(
            "last-session-stats.json path has no parent directory: {}",
            session.session_stats_path.display()
        ));
    };
    let mut temp = kernal_api::fs::TemporaryFile::new_in(parent).map_err(|err| {
        format!(
            "failed to create temp file for {}: {err}",
            session.session_stats_path.display()
        )
    })?;
    temp.write_all(json.as_bytes()).map_err(|err| {
        format!(
            "failed to write {}: {err}",
            session.session_stats_path.display()
        )
    })?;
    temp.persist(&session.session_stats_path).map_err(|err| {
        format!(
            "failed to persist {}: {err}",
            session.session_stats_path.display()
        )
    })?;
    if let Some(warning) = current_warning {
        return Err(format!(
            "wrote scoped {} without auxiliary daemon timings: {warning}",
            session.session_stats_path.display()
        ));
    }
    Ok(())
}

/// soldr#5211: the journal record beside the per-compile ones. It has an
/// `event` and no `outcome`, so it is never counted as a compile.
fn record_fresh_units_in_journal(
    journal: &std::path::Path,
    session: &crate::build_cache_session::BuildCacheSession,
) {
    use std::io::Write as _;
    let Some(count) = session.fresh_units.get() else {
        return;
    };
    let line = format!(
        "{}\n",
        serde_json::json!({
            "event": "session_fresh_units",
            "session_id": session.session_id,
            "fresh_units": count,
        })
    );
    // One write to an append handle, as the daemon's journal thread does.
    let written = journal
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(journal)?
                .write_all(line.as_bytes())
        });
    if let Err(err) = written {
        kernal_api::log::tracing::warn!("fresh units not journaled: {err}");
    }
}

/// Stamp the shared report so readers can detect a stale or concurrent
/// writer if this build could not finalize its own statistics (soldr#3540).
fn key_session_stats(mut stats: serde_json::Value, session_id: &str) -> serde_json::Value {
    stats["session_id"] = serde_json::json!(session_id);
    stats
}

/// Diff a session-end stats snapshot against the session-start baseline
/// into per-session `hits`/`misses`/`hit_rate`/… JSON. `None` when the
/// daemon was unreachable at end (no current snapshot to diff).
fn compute_session_stats(
    baseline: Option<&CompileStatsInfo>,
    current: Option<&CompileStatsInfo>,
) -> Option<serde_json::Value> {
    let (base, cur) = (baseline?, current?);
    let hits = cur.cache_hits.saturating_sub(base.cache_hits);
    let misses = cur.cache_misses.saturating_sub(base.cache_misses);
    let non_cacheable = cur.non_cacheable.saturating_sub(base.non_cacheable);
    let errors = cur.compile_errors.saturating_sub(base.compile_errors);
    let compilations = cur
        .total_compilations
        .saturating_sub(base.total_compilations);
    let time_saved_ms = cur.time_saved_ms.saturating_sub(base.time_saved_ms);
    let denom = hits + misses;
    let hit_rate = if denom > 0 {
        hits as f64 / denom as f64
    } else {
        0.0
    };
    let mut stats = serde_json::json!({
        "status": "ok",
        "hits": hits,
        "misses": misses,
        "non_cacheable": non_cacheable,
        "errors": errors,
        "compilations": compilations,
        "time_saved_ms": time_saved_ms,
        "hit_rate": hit_rate,
    });
    if let Some(staged) =
        staged_profile_delta(base.staged_profile.as_ref(), cur.staged_profile.as_ref())
    {
        stats["phase_profile"] = serde_json::json!({"staged": staged});
    }
    Some(stats)
}

fn staged_profile_delta(
    baseline: Option<&crate::daemon::protocol::StagedProfileInfo>,
    current: Option<&crate::daemon::protocol::StagedProfileInfo>,
) -> Option<crate::daemon::protocol::StagedProfileInfo> {
    let current = current?;
    let delta = |current: &std::collections::BTreeMap<String, u64>,
                 baseline: Option<&std::collections::BTreeMap<String, u64>>| {
        current
            .iter()
            .map(|(key, value)| {
                let baseline = baseline
                    .and_then(|values| values.get(key))
                    .copied()
                    .unwrap_or(0);
                (key.clone(), value.saturating_sub(baseline))
            })
            .collect()
    };
    Some(crate::daemon::protocol::StagedProfileInfo {
        counters: delta(&current.counters, baseline.map(|profile| &profile.counters)),
        timings_ns: delta(
            &current.timings_ns,
            baseline.map(|profile| &profile.timings_ns),
        ),
        bytes: delta(&current.bytes, baseline.map(|profile| &profile.bytes)),
        failures: delta(&current.failures, baseline.map(|profile| &profile.failures)),
    })
}

fn emit_session_start(output: &SessionStartOutput, json: bool) -> Result<(), SoldrError> {
    if json {
        // Single-line JSON keeps the output greppable by shell consumers
        // and `actions/core` parsers; see soldr#379 contract.
        let line = serde_json::to_string(output)
            .map_err(|e| SoldrError::Other(format!("failed to serialize session-start: {e}")))?;
        println!("{line}");
    } else {
        println!("ZCCACHE_SESSION_ID={}", output.session_id);
        println!("log: {}", output.log_path);
        println!("journal: {}", output.journal_path);
        println!("stats: {}", output.stats_path);
        if output.reused {
            println!("(reused existing session via ZCCACHE_SESSION_ID env var)");
        }
    }
    Ok(())
}

pub(crate) fn run_session_end_command(
    id: Option<String>,
    clear: bool,
    json: bool,
) -> Result<(), SoldrError> {
    let session_id = match id.or_else(|| {
        crate::core::EnvKey::ZccacheSessionId
            .var()
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }) {
        Some(value) => value,
        None => {
            return Err(SoldrError::Other(format!(
                "session-end requires --id or ${} to be set",
                crate::cache_lib::ZCCACHE_SESSION_ID_ENV_VAR
            )));
        }
    };
    validate_session_id(&session_id)?;

    let paths = SoldrPaths::new()?;
    let zccache_dir = session_cache_dir(&paths)?;

    // soldr#1368: diff the embedded zccache compile counters against the
    // baseline captured at `session start`. A missing baseline means the
    // session was never started here (or was already ended — the baseline
    // is consumed on end), so this is a no-op idempotent second call.
    let baseline = read_session_baseline(&zccache_dir, &session_id);
    let already_ended = baseline.is_none();
    let stats = if already_ended {
        None
    } else {
        let current = embedded_compile_stats(&paths);
        compute_session_stats(baseline.as_ref(), current.as_ref())
    };
    // Consume the baseline so a second `session end` is a clean no-op
    // (soldr#379 idempotency contract).
    let _ = std::fs::remove_file(session_baseline_path(&zccache_dir, &session_id)?);

    let cleared = if clear {
        clear_session_artifacts(&zccache_dir)?
    } else {
        false
    };

    let output = SessionEndOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "session-end",
        session_id: session_id.clone(),
        stats,
        already_ended,
        cleared,
    };

    if json {
        let line = serde_json::to_string(&output)
            .map_err(|e| SoldrError::Other(format!("failed to serialize session-end: {e}")))?;
        println!("{line}");
    } else {
        println!("session-end: {}", session_id);
        if output.already_ended {
            println!("  status: already-ended (no-op)");
        } else if let Some(stats) = &output.stats {
            if let Some(hits) = stats.get("hits").and_then(|v| v.as_u64()) {
                let misses = stats.get("misses").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("  hits/misses: {hits}/{misses}");
            }
            if let Some(rate) = stats.get("hit_rate").and_then(|v| v.as_f64()) {
                println!("  hit rate: {:.1}%", rate * 100.0);
            }
        }
        if cleared {
            println!("  cleared: journal/log/stats removed");
        }
    }
    Ok(())
}

fn clear_session_artifacts(zccache_dir: &std::path::Path) -> Result<bool, SoldrError> {
    let mut removed_any = false;
    for path in [
        crate::cache_lib::session_journal_path(zccache_dir),
        crate::cache_lib::session_log_path(zccache_dir),
        crate::cache_lib::session_stats_path(zccache_dir),
    ] {
        match std::fs::remove_file(&path) {
            Ok(()) => removed_any = true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(SoldrError::Other(format!(
                    "failed to remove {}: {err}",
                    path.display()
                )));
            }
        }
    }
    Ok(removed_any)
}

/// soldr#5211: rewriting a session's own report must not drop its count.
fn carry_fresh_units(previous: Option<&serde_json::Value>, next: &mut serde_json::Value) {
    let Some(previous) = previous.filter(|body| body.get("session_id") == next.get("session_id"))
    else {
        return;
    };
    if let Some(count) = previous.get("fresh_units") {
        next["fresh_units"] = count.clone();
    }
}

/// Capture final session statistics from the live daemon and resolve the
/// session identifier before `cache shutdown` stops the daemon or archives
/// logs (soldr#4615).
///
/// Without this, `setup-soldr` post-step invocations where `ZCCACHE_SESSION_ID`
/// is unset (or where `last-session-stats.json` was missing/0) shut down the
/// daemon first, archive under `no-session`, and leave `verify-compile-cache`
/// reading `0/0` even though compiles ran through zccache.
pub(super) fn resolve_shutdown_session_and_persist_stats(
    zccache_dir: &std::path::Path,
    env_session_id: Option<&str>,
    live_stats: Option<&CompileStatsInfo>,
    notes: &mut Vec<String>,
) -> Result<Option<String>, SoldrError> {
    use std::io::Write as _;

    let stats_path = crate::cache_lib::session_stats_path(zccache_dir);
    let existing_json = std::fs::read_to_string(&stats_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.trim()).ok());
    let existing_session_id = existing_json
        .as_ref()
        .and_then(|val| val.get("session_id"))
        .and_then(|val| val.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "no-session" && validate_session_id(id).is_ok())
        .map(str::to_owned);
    let existing_compilations = existing_json
        .as_ref()
        .map(|val| {
            let comps = val
                .get("compilations")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let hits = val
                .get("hits")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let misses = val
                .get("misses")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            comps.max(hits.saturating_add(misses))
        })
        .unwrap_or(0);

    let baseline = env_session_id.and_then(|id| read_session_baseline(zccache_dir, id));
    let mut effective_session_id = env_session_id.map(str::to_owned).or(existing_session_id);

    if let Some(current) = live_stats {
        let base_ref = baseline.as_ref().cloned().unwrap_or_default();
        if let Some(stats) = compute_session_stats(Some(&base_ref), Some(current)) {
            let delta_compilations = stats
                .get("compilations")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if delta_compilations > 0 && (baseline.is_some() || existing_compilations == 0) {
                let stats_session_id = effective_session_id.clone().unwrap_or_else(mint_session_id);
                let mut stats = key_session_stats(stats, &stats_session_id);
                carry_fresh_units(existing_json.as_ref(), &mut stats);
                let json = serde_json::to_string(&stats).map_err(|err| {
                    SoldrError::Other(format!(
                        "failed to serialize last-session-stats.json: {err}"
                    ))
                })?;
                if let Some(parent) = stats_path.parent() {
                    std::fs::create_dir_all(parent)?;
                    let mut temp =
                        kernal_api::fs::TemporaryFile::new_in(parent).map_err(|err| {
                            SoldrError::Other(format!(
                                "failed to create temp file for {}: {err}",
                                stats_path.display()
                            ))
                        })?;
                    temp.write_all(json.as_bytes())?;
                    temp.persist(&stats_path).map_err(|err| {
                        SoldrError::Other(format!(
                            "failed to persist {}: {err}",
                            stats_path.display()
                        ))
                    })?;
                }
                effective_session_id = Some(stats_session_id);
                notes.push(
                    "persisted live daemon session stats to last-session-stats.json before shutdown"
                        .into(),
                );
            }
        }
    }

    if let Some(session_id) = env_session_id {
        let _ = std::fs::remove_file(session_baseline_path(zccache_dir, session_id)?);
    }
    Ok(effective_session_id)
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub(crate) async fn run_cache_shutdown_command(
    archive_logs: Option<std::path::PathBuf>,
    no_depgraph_save: bool,
    shutdown_timeout_seconds: u64,
    wait: bool,
    json: bool,
) -> Result<(), SoldrError> {
    if archive_logs.is_some() && !wait {
        return Err(SoldrError::Other(
            "--archive-logs requires daemon quiescence and cannot be combined with --no-wait"
                .into(),
        ));
    }
    if wait && shutdown_timeout_seconds == 0 {
        return Err(SoldrError::Other(
            "--shutdown-timeout-seconds must be greater than zero".into(),
        ));
    }
    let paths = SoldrPaths::new()?;
    let zccache_dir = session_cache_dir(&paths)?;
    let mut notes: Vec<String> = Vec::new();
    let daemon_pid = crate::daemon::lifecycle::claimed_daemon_occupies_route(&paths);

    let mut output = CacheShutdownOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache shutdown",
        cache_dir: zccache_dir.display().to_string(),
        session_id: None,
        daemon_was_running: daemon_pid.is_some(),
        flush: None,
        shutdown_requested: false,
        daemon_stopped: false,
        daemon_exited: false,
        archive_dir: None,
        notes: Vec::new(),
    };
    let mut failure = None;

    let env_session_id = crate::core::EnvKey::ZccacheSessionId
        .var()
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|raw| validate_session_id(&raw))
        .transpose()?;

    // End the active session (consume its stats baseline) BEFORE stopping the
    // daemon so a following `session end` is a clean no-op (soldr#4615).
    let live_stats = daemon_pid
        .is_some()
        .then(|| embedded_compile_stats(&paths))
        .flatten();
    let persisted_stats = persist_shutdown_stats_before_stop(
        &zccache_dir,
        env_session_id.as_ref(),
        live_stats.as_ref(),
        &mut notes,
    )?;
    output.session_id = persisted_stats.session_id.clone();

    let sock = crate::daemon::server::server_sock_path(&paths);
    if no_depgraph_save {
        notes.push(
            "explicit pre-shutdown cache checkpoint skipped by --no-depgraph-save; \
             graceful daemon shutdown still runs its internal flush"
                .into(),
        );
    } else if daemon_pid.is_some() {
        match crate::daemon::client::flush_caches(&sock) {
            Ok(report) => {
                output.daemon_was_running = true;
                if report.is_complete() {
                    notes.push("embedded zccache checkpoint completed".into());
                } else {
                    failure = Some(incomplete_flush_message(&report));
                    notes.push("embedded zccache checkpoint was incomplete".into());
                }
                output.flush = Some(report);
            }
            Err(crate::daemon::client::ClientError::NotRunning) => {}
            Err(err) => {
                let message = format!("embedded zccache checkpoint failed: {err:?}");
                notes.push(message.clone());
                failure = Some(message);
            }
        }
    }

    if daemon_pid.is_none() {
        output.daemon_exited = true;
        notes.push("soldr-daemon was already stopped".into());
    } else {
        match shutdown_daemon_after_stats(&persisted_stats, &sock) {
            Ok(responder) => {
                output.daemon_was_running = true;
                output.shutdown_requested = true;
                let timeout = if wait {
                    std::time::Duration::from_secs(shutdown_timeout_seconds)
                } else {
                    std::time::Duration::ZERO
                };
                let outcome = crate::daemon::lifecycle::wait_for_shutdown_responder(
                    &paths, &sock, responder, timeout,
                );
                output.daemon_exited = outcome.is_complete();
                output.daemon_stopped = output.daemon_exited;
                if wait && !output.daemon_exited {
                    failure.get_or_insert_with(|| {
                        format!(
                        "soldr-daemon generation {} (pid {}) acknowledged shutdown but is still \
                         completing its graceful flush after {shutdown_timeout_seconds}s; it was \
                         not force-killed",
                        responder.generation, responder.pid,
                    )
                    });
                }
            }
            Err(crate::daemon::client::ClientError::NotRunning) => {
                output.daemon_exited = true;
                notes.push("soldr-daemon was already stopped".into());
            }
            Err(err) => {
                notes.push(format!(
                    "wire shutdown failed ({err:?}); attempting verified-PID displacement"
                ));
                if daemon_pid.is_some()
                    && crate::daemon::lifecycle::displace_stale_daemon(
                        &paths,
                        Some(crate::daemon::lifecycle::LifecycleSource::Cli),
                    )
                {
                    output.daemon_stopped = true;
                    output.daemon_exited = true;
                    notes.push("soldr-daemon stopped through verified-PID fallback".into());
                } else {
                    failure.get_or_insert_with(|| {
                        format!(
                            "daemon shutdown failed without a trusted acknowledgement or \
                         signal-safe PID: {err:?}"
                        )
                    });
                }
            }
        }
    }

    // Archive only after the daemon generation is proven quiescent. Copying
    // earlier races the final event/index flush and produces partial logs.
    if let Some(archive_root) = archive_logs.as_ref() {
        if output.daemon_exited {
            let session_id = output
                .session_id
                .clone()
                .or_else(|| env_session_id.as_ref().map(|id| id.as_str().to_owned()))
                .unwrap_or_else(|| "no-session".to_string());
            validate_session_id(&session_id)?;
            let target = archive_root.join(&session_id);
            std::fs::create_dir_all(&target)?;
            let mut copied = 0u32;
            for path in [
                crate::cache_lib::session_log_path(&zccache_dir),
                crate::cache_lib::session_journal_path(&zccache_dir),
                crate::cache_lib::session_stats_path(&zccache_dir),
            ] {
                if !path.exists() {
                    continue;
                }
                if let Some(filename) = path.file_name() {
                    std::fs::copy(&path, target.join(filename))?;
                    copied += 1;
                } else {
                    failure.get_or_insert_with(|| {
                        format!("session artifact has no filename: {}", path.display())
                    });
                }
            }
            output.archive_dir = Some(target.display().to_string());
            notes.push(format!(
                "archived {copied} session file(s) to {} after daemon quiescence",
                target.display()
            ));
        } else {
            failure.get_or_insert_with(|| {
                "refusing to archive session logs before the daemon is quiescent".into()
            });
        }
    }

    output.notes = notes;

    if json {
        let line = serde_json::to_string(&output)
            .map_err(|e| SoldrError::Other(format!("failed to serialize cache shutdown: {e}")))?;
        println!("{line}");
    } else {
        println!("soldr cache shutdown");
        if let Some(session_id) = &output.session_id {
            println!("  session-end: {session_id}");
        }
        if let Some(archive) = &output.archive_dir {
            println!("  archive: {archive}");
        }
        println!(
            "  soldr-daemon: {}",
            if output.daemon_exited {
                "stopped"
            } else if output.shutdown_requested {
                "shutdown requested"
            } else {
                "already absent"
            }
        );
        for note in &output.notes {
            println!("  note: {note}");
        }
    }
    if let Some(message) = failure {
        return Err(SoldrError::Other(message));
    }
    Ok(())
}

pub(crate) async fn run_cache_flush_command(json: bool) -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    let zccache_dir = managed_zccache_cache_dir(&paths)?;
    let mut output = CacheFlushOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache flush",
        cache_dir: zccache_dir.display().to_string(),
        flushed: false,
        stats: None,
        notes: Vec::new(),
    };

    // soldr#1368: flush the soldr-daemon embedded zccache state to disk
    // (artifact index, depgraph snapshot, metadata cache) so archives taken
    // afterwards restore with warm rustc hits. There is no separate managed
    // zccache daemon to flush any more.
    let sock = crate::daemon::server::server_sock_path(&paths);
    let failure = match crate::daemon::client::flush_caches(&sock) {
        Ok(report) => {
            output.flushed = report.is_complete();
            let failure = if report.is_complete() {
                output
                    .notes
                    .push("embedded zccache checkpoint completed".into());
                None
            } else {
                output
                    .notes
                    .push("embedded zccache checkpoint was incomplete".into());
                Some(incomplete_flush_message(&report))
            };
            output.stats = Some(report);
            failure
        }
        Err(err) => {
            let message = format!("soldr-daemon embedded flush unavailable: {err:?}");
            output.notes.push(message.clone());
            Some(message)
        }
    };

    if json {
        let line = serde_json::to_string(&output)
            .map_err(|e| SoldrError::Other(format!("failed to serialize cache flush: {e}")))?;
        println!("{line}");
    } else {
        println!("soldr cache flush");
        let status = match output.stats.as_ref() {
            Some(report) if report.is_complete() => "completed",
            Some(_) => "incomplete",
            None => "unavailable",
        };
        println!("  status: {}", status);
        for note in &output.notes {
            println!("  note: {note}");
        }
    }
    if let Some(message) = failure {
        return Err(SoldrError::Other(message));
    }
    Ok(())
}

fn incomplete_flush_message(report: &CacheFlushInfo) -> String {
    format!(
        "embedded zccache checkpoint incomplete: {}",
        report.incomplete_reason()
    )
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
