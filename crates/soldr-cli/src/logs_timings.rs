//! `soldr logs timings` — per-unit build timeline, hit/miss summary, queue
//! wait, slowest units, and estimated critical path (soldr#4638).
//!
//! Reads the single launch's archived `compile_journal.jsonl` (or an explicit
//! `--journal <path>`, e.g. from a CI `build-logs-*` artifact), so unit counts
//! match the build's unit count without double-counting across history dirs
//! and without adding any clock reads or writes to the shim's hit path.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::core::{SoldrError, SoldrPaths};

const SCHEMA_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct TimingUnit {
    pub crate_name: String,
    pub crate_type: Option<String>,
    pub outcome: String,
    pub miss_reason: Option<String>,
    pub start_ms: f64,
    pub end_ms: f64,
    pub duration_ms: f64,
    pub queue_wait_ms: f64,
    pub exit_code: Option<i32>,
    pub peak_rss_bytes: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct CriticalPathSummary {
    pub estimated: bool,
    pub total_ms: f64,
    pub unit_count: usize,
    pub units: Vec<TimingUnit>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub(crate) struct LogsTimingsOutput {
    pub schema_version: u32,
    pub command: &'static str,
    pub launch_id: Option<String>,
    pub journal_path: PathBuf,
    pub unit_count: usize,
    pub hits: usize,
    pub misses: usize,
    pub non_cacheable: usize,
    pub errors: usize,
    pub hit_rate: Option<f64>,
    pub wall_ms: f64,
    pub cpu_sum_ms: f64,
    pub avg_concurrency: Option<f64>,
    pub slowest_units: Vec<TimingUnit>,
    pub estimated_critical_path: CriticalPathSummary,
    pub units: Vec<TimingUnit>,
}

#[derive(Deserialize)]
struct RawJournalLine {
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    #[serde(default)]
    ts: Option<String>,
    #[serde(default)]
    latency_ns: Option<u64>,
    #[serde(default)]
    admission_wait_ns: Option<u64>,
    #[serde(default)]
    permit_wait_ns: Option<u64>,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    miss_reason: Option<String>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    child_peak_rss_bytes: Option<u64>,
    #[serde(default)]
    tree_peak_rss_bytes: Option<u64>,
    #[serde(default)]
    compiler: Option<String>,
    /// Set on session records, which are not compile units (soldr#5211).
    #[serde(default)]
    event: Option<String>,
}

pub(crate) fn run_logs_timings(
    launch_id: Option<&str>,
    journal: Option<&Path>,
    slowest: usize,
    json: bool,
) -> Result<i32, SoldrError> {
    let (resolved_launch_id, journal_path) = if let Some(path) = journal {
        (launch_id.map(str::to_owned), path.to_path_buf())
    } else {
        let paths = SoldrPaths::new()?;
        resolve_launch_journal(&paths, launch_id)?
    };
    let output = build_timings_report(resolved_launch_id, &journal_path, slowest)?;
    if json {
        let rendered = serde_json::to_string_pretty(&output)
            .map_err(|err| SoldrError::Other(format!("failed to serialize timings JSON: {err}")))?;
        println!("{rendered}");
    } else {
        emit_human(&output);
    }
    Ok(0)
}

fn resolve_launch_journal(
    paths: &SoldrPaths,
    launch_id: Option<&str>,
) -> Result<(Option<String>, PathBuf), SoldrError> {
    let target_id = if let Some(id) = launch_id {
        id.to_owned()
    } else {
        let list = crate::logs_cmd::collect_logs_list_output_for_paths(paths, 1)?;
        list.launches
            .first()
            .map(|entry| entry.id.clone())
            .ok_or_else(|| {
                SoldrError::Other(
                    "no recorded builds found; run a `soldr cargo` build or pass `--journal <path>`"
                        .to_string(),
                )
            })?
    };
    let shown = crate::logs_cmd::collect_logs_show_output_for_paths(paths, &target_id)?;
    let logs = shown.launch.logs.as_ref();
    let candidate = logs
        .and_then(|l| l.archived_compile_journal_path.as_deref())
        .or_else(|| logs.and_then(|l| l.compile_journal_path.as_deref()))
        .or_else(|| logs.and_then(|l| l.archived_journal_path.as_deref()))
        .or_else(|| logs.and_then(|l| l.journal_path.as_deref()))
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .ok_or_else(|| {
            SoldrError::Other(format!(
                "launch `{}` has no readable compile_journal.jsonl; pass `--journal <path>`",
                shown.launch.id
            ))
        })?;
    Ok((Some(shown.launch.id), candidate))
}

fn parse_journal_units(raw: &str) -> Vec<TimingUnit> {
    let mut parsed_units = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<RawJournalLine>(trimmed) else {
            continue;
        };
        if record.event.is_some() {
            continue;
        }
        let duration_ms = record.latency_ns.unwrap_or(0) as f64 / 1_000_000.0;
        let end_epoch_ms = record
            .ts
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .unwrap_or(duration_ms);
        let start_epoch_ms = (end_epoch_ms - duration_ms).max(0.0);
        let queue_wait_ms = record
            .admission_wait_ns
            .or(record.permit_wait_ns)
            .unwrap_or(0) as f64
            / 1_000_000.0;
        let outcome = record
            .outcome
            .as_deref()
            .unwrap_or("unknown")
            .to_ascii_lowercase();
        let (crate_name, crate_type) = extract_unit_identity(&record);
        parsed_units.push(TimingUnit {
            crate_name,
            crate_type,
            outcome,
            miss_reason: record.miss_reason,
            start_ms: start_epoch_ms,
            end_ms: end_epoch_ms,
            duration_ms,
            queue_wait_ms,
            exit_code: record.exit_code,
            peak_rss_bytes: record.tree_peak_rss_bytes.or(record.child_peak_rss_bytes),
        });
    }
    parsed_units
}

pub(crate) fn build_timings_report(
    launch_id: Option<String>,
    journal_path: &Path,
    slowest_limit: usize,
) -> Result<LogsTimingsOutput, SoldrError> {
    let raw = std::fs::read_to_string(journal_path).map_err(|err| {
        SoldrError::Other(format!(
            "failed to read compile journal {}: {err}",
            journal_path.display()
        ))
    })?;
    let mut parsed_units = parse_journal_units(&raw);

    let origin_ms = parsed_units
        .iter()
        .map(|u| u.start_ms)
        .fold(f64::INFINITY, f64::min);
    let origin_ms = if origin_ms.is_finite() {
        origin_ms
    } else {
        0.0
    };
    for unit in &mut parsed_units {
        unit.start_ms = (unit.start_ms - origin_ms).max(0.0);
        unit.end_ms = (unit.end_ms - origin_ms).max(unit.start_ms);
    }
    parsed_units.sort_by(|a, b| {
        a.start_ms
            .total_cmp(&b.start_ms)
            .then_with(|| a.end_ms.total_cmp(&b.end_ms))
            .then_with(|| a.crate_name.cmp(&b.crate_name))
    });

    let mut hits = 0usize;
    let mut misses = 0usize;
    let mut non_cacheable = 0usize;
    let mut errors = 0usize;
    for unit in &parsed_units {
        match unit.outcome.as_str() {
            "hit" => hits += 1,
            "miss" => misses += 1,
            "non_cacheable" => non_cacheable += 1,
            "error" => errors += 1,
            _ => {}
        }
    }
    let cacheable = hits + misses;
    let hit_rate = (cacheable > 0).then_some(hits as f64 / cacheable as f64);
    let wall_ms = parsed_units
        .iter()
        .map(|u| u.end_ms)
        .fold(0.0_f64, f64::max);
    let cpu_sum_ms: f64 = parsed_units.iter().map(|u| u.duration_ms).sum();
    let avg_concurrency = (wall_ms > 0.0).then_some(cpu_sum_ms / wall_ms);

    let mut slowest_units = parsed_units.clone();
    slowest_units.sort_by(|a, b| {
        b.duration_ms
            .total_cmp(&a.duration_ms)
            .then_with(|| a.crate_name.cmp(&b.crate_name))
    });
    slowest_units.truncate(slowest_limit.max(1));

    let estimated_critical_path = estimate_critical_path(&parsed_units);

    Ok(LogsTimingsOutput {
        schema_version: SCHEMA_VERSION,
        command: "logs timings",
        launch_id,
        journal_path: journal_path.to_path_buf(),
        unit_count: parsed_units.len(),
        hits,
        misses,
        non_cacheable,
        errors,
        hit_rate,
        wall_ms,
        cpu_sum_ms,
        avg_concurrency,
        slowest_units,
        estimated_critical_path,
        units: parsed_units,
    })
}

/// Estimate the critical path via weighted interval scheduling over the
/// recorded `(start_ms, end_ms]` spans: finds the maximum-duration chain of
/// non-overlapping units. Explicitly labeled `estimated: true` because
/// jobserver/admission waits are inferred from timestamps rather than a full
/// Cargo dependency graph (soldr#4638).
pub(crate) fn estimate_critical_path(units: &[TimingUnit]) -> CriticalPathSummary {
    if units.is_empty() {
        return CriticalPathSummary {
            estimated: true,
            total_ms: 0.0,
            unit_count: 0,
            units: Vec::new(),
        };
    }
    let mut by_end: Vec<usize> = (0..units.len()).collect();
    by_end.sort_by(|&a, &b| {
        units[a]
            .end_ms
            .total_cmp(&units[b].end_ms)
            .then_with(|| units[a].start_ms.total_cmp(&units[b].start_ms))
    });
    let n = by_end.len();
    let mut best_weight = vec![0.0_f64; n];
    let mut prev: Vec<Option<usize>> = vec![None; n];
    let mut overall_best_idx = 0usize;
    let mut overall_best_weight = -1.0_f64;

    for i in 0..n {
        let u = &units[by_end[i]];
        let mut best_before = 0.0_f64;
        let mut best_prev = None;
        for j in 0..i {
            if units[by_end[j]].end_ms <= u.start_ms + 0.001 && best_weight[j] > best_before {
                best_before = best_weight[j];
                best_prev = Some(j);
            }
        }
        best_weight[i] = best_before + u.duration_ms;
        prev[i] = best_prev;
        if best_weight[i] > overall_best_weight {
            overall_best_weight = best_weight[i];
            overall_best_idx = i;
        }
    }

    let mut chain = Vec::new();
    let mut cursor = Some(overall_best_idx);
    while let Some(idx) = cursor {
        chain.push(units[by_end[idx]].clone());
        cursor = prev[idx];
    }
    chain.reverse();
    let total_ms: f64 = chain.iter().map(|u| u.duration_ms).sum();
    CriticalPathSummary {
        estimated: true,
        total_ms,
        unit_count: chain.len(),
        units: chain,
    }
}

fn extract_unit_identity(record: &RawJournalLine) -> (String, Option<String>) {
    let mut crate_name: Option<String> = None;
    let mut crate_type: Option<String> = None;
    let mut idx = 0;
    while idx < record.args.len() {
        let arg = record.args[idx].as_str();
        if arg == "--crate-name" {
            if let Some(val) = record.args.get(idx + 1) {
                crate_name = Some(val.clone());
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--crate-name=") {
            crate_name = Some(val.to_owned());
        } else if arg == "--crate-type" {
            if let Some(val) = record.args.get(idx + 1) {
                crate_type = Some(val.clone());
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--crate-type=") {
            crate_type = Some(val.to_owned());
        }
        idx += 1;
    }
    if crate_name.is_none() {
        let env_map: BTreeMap<&str, &str> = record
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if let Some(name) = env_map
            .get("CARGO_CRATE_NAME")
            .or_else(|| env_map.get("CARGO_PKG_NAME"))
        {
            crate_name = Some((*name).to_owned());
        }
    }
    if crate_name.is_none() {
        crate_name = record
            .args
            .iter()
            .rev()
            .find(|a| !a.starts_with('-') && a.contains('.'))
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| {
                record
                    .compiler
                    .as_deref()
                    .and_then(|c| Path::new(c).file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            });
    }
    (
        crate_name.unwrap_or_else(|| "unknown".to_string()),
        crate_type,
    )
}

/// Parse an RFC-3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS(.frac)?Z`) into
/// milliseconds since the Unix epoch without pulling in an extra date crate.
fn parse_rfc3339_ms(ts: &str) -> Option<f64> {
    let ts = ts.trim().strip_suffix('Z')?;
    let (date, time) = ts.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (time, "0"),
    };
    let mut t = hms.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    let days = days_from_civil(year, month, day)?;
    let whole_ms = ((days * 86_400 + hour * 3600 + min * 60 + sec) * 1000) as f64;
    let frac_digits: String = frac.chars().take(6).collect();
    let frac_val: f64 = frac_digits.parse::<u64>().ok()? as f64;
    let scale = 10_f64.powi(frac_digits.len() as i32 - 3);
    let frac_ms = if scale > 0.0 { frac_val / scale } else { 0.0 };
    Some(whole_ms + frac_ms)
}

/// Howard Hinnant's civil-from-days inverse (UTC days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn emit_human(output: &LogsTimingsOutput) {
    println!(
        "soldr logs timings ({} units: {} hit, {} miss, {} non_cacheable, {} error)",
        output.unit_count, output.hits, output.misses, output.non_cacheable, output.errors
    );
    println!(
        "  wall: {:.1} ms  cpu_sum: {:.1} ms  avg_concurrency: {:.2}x  hit_rate: {}",
        output.wall_ms,
        output.cpu_sum_ms,
        output.avg_concurrency.unwrap_or(0.0),
        output
            .hit_rate
            .map(|r| format!("{:.1}%", r * 100.0))
            .unwrap_or_else(|| "n/a".to_string())
    );
    println!(
        "  estimated critical path: {:.1} ms across {} unit(s) (estimated)",
        output.estimated_critical_path.total_ms, output.estimated_critical_path.unit_count
    );
    if !output.slowest_units.is_empty() {
        println!("\nSlowest units:");
        for unit in &output.slowest_units {
            println!(
                "  {:>8.1} ms  [{:<5}]  start={:>7.1} ms  end={:>7.1} ms  wait={:>5.1} ms  {}",
                unit.duration_ms,
                unit.outcome,
                unit.start_ms,
                unit.end_ms,
                unit.queue_wait_ms,
                unit.crate_name
            );
        }
    }
}

#[cfg(test)]
#[path = "logs_timings_tests.rs"]
mod tests;
