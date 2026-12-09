//! Visibility and concurrency capping for explicit `ZCCACHE_DISABLE=1` bypasses (soldr#4203).
//!
//! When a caller sets `ZCCACHE_DISABLE=1`, compiles skip both the cache and the
//! daemon's admission semaphore. Without a front-door cap, each bypassed build
//! fans out to Cargo's full logical-CPU count and can overload a shared host.
//! This module:
//! 1. Caps Cargo's `-j` / `CARGO_BUILD_JOBS` to the configured compile slots
//!    (`core::jobs::resolve_compile_jobs`) so a bypassed build stays within the
//!    host budget.
//! 2. Emits a concise one-line warning on stderr so bypasses never run silently.
//! 3. Appends a JSONL record under `<root>/logs/cache-bypasses.jsonl` and rolls
//!    it up into `soldr status`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::core::jobs::{resolve_compile_jobs, ResolvedJobs};
use crate::core::{SoldrConfig, SoldrPaths};

/// Filename under `<root>/logs/` recording explicit cache-bypass sessions.
const BYPASS_LOG_FILENAME: &str = "cache-bypasses.jsonl";

/// Maximum recent entries surfaced in `soldr status`.
pub(crate) const STATUS_RECENT_LIMIT: usize = 5;

/// One recorded cache-bypass session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct BypassEntry {
    pub ts_ms: u64,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subcommand: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jobs_cap: Option<usize>,
}

/// Rollup of cache-bypass sessions surfaced in `soldr status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct BypassRollup {
    pub total: usize,
    pub recent: Vec<BypassEntry>,
}

/// Path to `<root>/logs/cache-bypasses.jsonl`.
#[must_use]
pub(crate) fn bypass_log_path(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("logs").join(BYPASS_LOG_FILENAME)
}

/// Resolve the compile-slot budget that governs a `ZCCACHE_DISABLE=1` run.
pub(crate) fn resolve_bypass_slot_budget(paths: &SoldrPaths) -> ResolvedJobs {
    let config_limit = SoldrConfig::load(&paths.config_file)
        .ok()
        .and_then(|c| c.jobs.max_parallel_compiles);
    resolve_compile_jobs(config_limit)
}

/// Compute the `CARGO_BUILD_JOBS` value to export when capping an uncached
/// build to `max_slots`.
///
/// - Unset -> `Some(max_slots)`.
/// - Positive integer `n > max_slots` -> `Some(max_slots)`.
/// - Positive integer `n <= max_slots` -> `None` (caller's tighter cap stands).
/// - Non-numeric / invalid value -> `None` (let Cargo report the syntax error).
#[must_use]
pub(crate) fn capped_cargo_build_jobs_env(
    existing_env: Option<&str>,
    max_slots: usize,
) -> Option<usize> {
    let max_slots = max_slots.max(1);
    match existing_env.map(str::trim).filter(|raw| !raw.is_empty()) {
        None => Some(max_slots),
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n > max_slots => Some(max_slots),
            _ => None,
        },
    }
}

/// Rewrite any explicit `-j N` / `--jobs N` / `-jN` / `--jobs=N` before `--`
/// whose numeric value exceeds `max_slots` down to `max_slots`.
#[must_use]
pub(crate) fn cap_cargo_jobs_args(args: &[String], max_slots: usize) -> Vec<String> {
    let max_slots = max_slots.max(1);
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    let mut past_sep = false;
    while i < args.len() {
        let arg = &args[i];
        if past_sep {
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            past_sep = true;
            out.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "-j" || arg == "--jobs" {
            out.push(arg.clone());
            if let Some(next) = args.get(i + 1) {
                if let Ok(n) = next.trim().parse::<usize>() {
                    if n > max_slots {
                        out.push(max_slots.to_string());
                        i += 2;
                        continue;
                    }
                }
                out.push(next.clone());
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--jobs=") {
            if let Ok(n) = rest.trim().parse::<usize>() {
                if n > max_slots {
                    out.push(format!("--jobs={max_slots}"));
                    i += 1;
                    continue;
                }
            }
        } else if let Some(rest) = arg.strip_prefix("-j") {
            if !rest.is_empty() {
                if let Ok(n) = rest.trim().parse::<usize>() {
                    if n > max_slots {
                        out.push(format!("-j{max_slots}"));
                        i += 1;
                        continue;
                    }
                }
            }
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

/// Format the one-line warning emitted on stderr when `ZCCACHE_DISABLE=1` is set.
#[must_use]
pub(crate) fn format_bypass_warning(budget: ResolvedJobs, capped: bool) -> String {
    if capped {
        format!(
            "soldr warning: ZCCACHE_DISABLE=1 bypasses the compile cache; \
             capping Cargo concurrency to {} slot(s) (source: {})",
            budget.jobs,
            budget.source.describe(),
        )
    } else {
        "soldr warning: ZCCACHE_DISABLE=1 bypasses the compile cache for this invocation"
            .to_string()
    }
}

/// Apply the concurrency cap, emit the one-line visibility warning, and record
/// the bypass session for `soldr status`.
pub(crate) fn enforce_and_record_zccache_disable(
    command: &mut std::process::Command,
    paths: &SoldrPaths,
    subcommand: Option<&str>,
    build_like_cargo: bool,
) -> ResolvedJobs {
    let budget = resolve_bypass_slot_budget(paths);
    let existing_env = std::env::var("CARGO_BUILD_JOBS").ok();
    if build_like_cargo {
        if let Some(cap) = capped_cargo_build_jobs_env(existing_env.as_deref(), budget.jobs) {
            command.env("CARGO_BUILD_JOBS", cap.to_string());
        }
    }
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("{}", format_bypass_warning(budget, build_like_cargo));
    }
    let _ = record_bypass(
        &bypass_log_path(paths),
        "ZCCACHE_DISABLE=1",
        subcommand,
        build_like_cargo.then_some(budget.jobs),
    );
    budget
}

/// Append one JSONL bypass event. Best-effort: callers ignore errors so logging
/// can never fail a build.
pub(crate) fn record_bypass(
    path: &Path,
    reason: &str,
    subcommand: Option<&str>,
    jobs_cap: Option<usize>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let line = serde_json::json!({
        "schema_version": 1,
        "event": "cache_bypass",
        "ts_ms": ts_ms,
        "reason": reason,
        "subcommand": subcommand,
        "jobs_cap": jobs_cap,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

/// Parse the bypass JSONL into a rollup. Pure and tolerant of corrupt lines.
#[must_use]
pub(crate) fn summarize(jsonl: &str, max_recent: usize) -> BypassRollup {
    let mut entries = Vec::new();
    for line in jsonl.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("event").and_then(|v| v.as_str()) != Some("cache_bypass") {
            continue;
        }
        let ts_ms = value.get("ts_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        let reason = value
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("ZCCACHE_DISABLE=1")
            .to_string();
        let subcommand = value
            .get("subcommand")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let jobs_cap = value
            .get("jobs_cap")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        entries.push(BypassEntry {
            ts_ms,
            reason,
            subcommand,
            jobs_cap,
        });
    }
    let total = entries.len();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.ts_ms));
    entries.truncate(max_recent);
    BypassRollup {
        total,
        recent: entries,
    }
}

/// Collect the bypass rollup for `soldr status`.
#[must_use]
pub(crate) fn collect(paths: &SoldrPaths, max_recent: usize) -> BypassRollup {
    let path = bypass_log_path(paths);
    match std::fs::read_to_string(&path) {
        Ok(text) => summarize(&text, max_recent),
        Err(_) => BypassRollup::default(),
    }
}

/// Render the human `soldr status` section for recorded cache bypasses.
#[must_use]
pub(crate) fn render_section(rollup: &BypassRollup) -> Vec<String> {
    if rollup.total == 0 {
        return vec!["cache bypasses: none recorded".to_string()];
    }
    let mut lines = vec![format!(
        "cache bypasses: {} session(s) bypassed the compile cache",
        rollup.total
    )];
    for entry in &rollup.recent {
        let sub = entry.subcommand.as_deref().unwrap_or("cargo");
        match entry.jobs_cap {
            Some(cap) => lines.push(format!("  - {} ({sub}, capped to -j{cap})", entry.reason)),
            None => lines.push(format!("  - {} ({sub})", entry.reason)),
        }
    }
    lines
}

/// Print the `soldr status` cache-bypass section.
pub(crate) fn print_section(rollup: &BypassRollup) {
    for line in render_section(rollup) {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::jobs::JobsSource;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn capped_cargo_build_jobs_enforces_slot_ceiling() {
        assert_eq!(capped_cargo_build_jobs_env(None, 6), Some(6));
        assert_eq!(capped_cargo_build_jobs_env(Some(""), 6), Some(6));
        assert_eq!(capped_cargo_build_jobs_env(Some("16"), 6), Some(6));
        assert_eq!(capped_cargo_build_jobs_env(Some("6"), 6), None);
        assert_eq!(capped_cargo_build_jobs_env(Some("3"), 6), None);
        assert_eq!(capped_cargo_build_jobs_env(Some("notanumber"), 6), None);
    }

    #[test]
    fn cap_cargo_jobs_args_clamps_flags_before_separator_only() {
        assert_eq!(
            cap_cargo_jobs_args(&s(&["build", "-j", "32", "--", "-j", "99"]), 6),
            s(&["build", "-j", "6", "--", "-j", "99"])
        );
        assert_eq!(
            cap_cargo_jobs_args(&s(&["test", "--jobs=16", "-j12"]), 4),
            s(&["test", "--jobs=4", "-j4"])
        );
        assert_eq!(
            cap_cargo_jobs_args(&s(&["build", "-j", "2"]), 6),
            s(&["build", "-j", "2"])
        );
    }

    #[test]
    fn bypass_warning_names_disable_and_slot_cap() {
        let budget = ResolvedJobs {
            jobs: 8,
            source: JobsSource::SoldrJobsEnv,
        };
        let line = format_bypass_warning(budget, true);
        assert!(line.contains("ZCCACHE_DISABLE=1"), "{line}");
        assert!(line.contains("8 slot(s)"), "{line}");
        assert_eq!(line.lines().count(), 1);
    }

    #[test]
    fn record_and_collect_surface_bypass_in_status() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        assert_eq!(collect(&paths, STATUS_RECENT_LIMIT).total, 0);
        assert_eq!(
            render_section(&collect(&paths, STATUS_RECENT_LIMIT)),
            vec!["cache bypasses: none recorded".to_string()]
        );

        record_bypass(
            &bypass_log_path(&paths),
            "ZCCACHE_DISABLE=1",
            Some("build"),
            Some(6),
        )
        .unwrap();
        let rollup = collect(&paths, STATUS_RECENT_LIMIT);
        assert_eq!(rollup.total, 1);
        assert_eq!(rollup.recent[0].reason, "ZCCACHE_DISABLE=1");
        assert_eq!(rollup.recent[0].subcommand.as_deref(), Some("build"));
        assert_eq!(rollup.recent[0].jobs_cap, Some(6));

        let rendered = render_section(&rollup).join("\n");
        assert!(
            rendered.contains("1 session(s) bypassed the compile cache"),
            "{rendered}"
        );
        assert!(
            rendered.contains("ZCCACHE_DISABLE=1 (build, capped to -j6)"),
            "{rendered}"
        );
    }
}
