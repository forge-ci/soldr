//! The verdict on one process, as text and as JSON.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use super::watch::{Sample, SuspectCounts, WatchPolicy};
use super::{Reading, ResourceSnapshot};

/// Growth is compared across this many equal parts of the history.
const PARTS: usize = 4;
/// Fewer samples than this cannot show growth.
const MIN_SAMPLES: usize = PARTS * 3;
/// A rate per hour from less history than this is noise.
const MIN_RATE_HISTORY: Duration = Duration::from_secs(60);

/// Whether a process leaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Watched for long enough, and nothing looks leaked.
    Ok,
    /// Something grows or lingers, but not clearly enough to call it a leak.
    Suspect,
    /// Handles are leaked. This is a bug in the process.
    Leaking,
    /// Not enough was seen to say. This is not a pass.
    Unknown,
}

impl Verdict {
    /// The name used in text and JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Suspect => "suspect",
            Self::Leaking => "leaking",
            Self::Unknown => "unknown",
        }
    }
}

/// How the process changed while it was watched.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct ResourceTrend {
    /// How long the process has been watched.
    pub watched: Duration,
    /// Samples in the history.
    pub samples: usize,
    /// Handles when watching began.
    pub baseline_handles: Option<u64>,
    /// The most handles seen.
    pub peak_handles: Option<u64>,
    /// Change in handles per hour, over the kept history.
    pub handles_per_hour: Option<f64>,
    /// Resident bytes when watching began.
    pub baseline_resident_bytes: Option<u64>,
    /// Change in resident bytes per hour, over the kept history.
    pub resident_bytes_per_hour: Option<f64>,
}

impl ResourceTrend {
    pub(super) fn new(
        samples: &VecDeque<Sample>,
        baseline: Sample,
        now: Sample,
        peak_handles: Option<u64>,
    ) -> Self {
        let per_hour = |value: fn(&Sample) -> Option<u64>| {
            let oldest = samples.front()?;
            let history = now.at.saturating_duration_since(oldest.at);
            let rise = value(&now)? as f64 - value(oldest)? as f64;
            (history >= MIN_RATE_HISTORY).then_some(rise * 3600.0 / history.as_secs_f64())
        };
        Self {
            watched: now.at.saturating_duration_since(baseline.at),
            samples: samples.len(),
            baseline_handles: baseline.handles,
            peak_handles,
            handles_per_hour: per_hour(|sample| sample.handles),
            baseline_resident_bytes: baseline.resident_bytes,
            resident_bytes_per_hour: per_hour(|sample| sample.resident_bytes),
        }
    }
}

/// The answer to one status query.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ResourceReport {
    /// Whether the process leaks.
    pub verdict: Verdict,
    /// Why, most important first.
    pub evidence: Vec<String>,
    /// What to run next. `None` when the verdict is `ok`.
    pub next_command: Option<String>,
    /// Requests or jobs in progress.
    pub active_work: u64,
    /// Closed-peer sockets that stayed for the whole persistence time.
    pub leaked_sockets: u64,
    /// Connections that waited for a request for the whole persistence time.
    pub leaked_waiting_connections: u64,
    /// What the process holds.
    pub snapshot: ResourceSnapshot,
    /// How that changed.
    pub trend: ResourceTrend,
}

/// How far the lowest value in each part of the history rose, if it rose in
/// every part while the lowest load did not.
///
/// The lowest value is what remains when work ends, so a busy process that
/// returns its handles does not count, whatever its peak.
fn floor_growth(
    samples: &VecDeque<Sample>,
    value: fn(&Sample) -> Option<u64>,
) -> Option<(u64, u64)> {
    if samples.len() < MIN_SAMPLES {
        return None;
    }
    let part = samples.len() / PARTS;
    let skipped = samples.len() - part * PARTS;
    let mut floors = [(0_u64, 0_u64); PARTS];
    for (index, floor) in floors.iter_mut().enumerate() {
        let in_part = || samples.iter().skip(skipped + index * part).take(part);
        *floor = (
            in_part().filter_map(value).min()?,
            in_part().map(|sample| sample.active_work).min()?,
        );
    }
    let rises = floors.windows(2).all(|pair| pair[1].0 > pair[0].0);
    let (first, last) = (floors[0], floors[PARTS - 1]);
    (rises && last.1 <= first.1).then_some((first.0, last.0))
}

fn grew_by(growth: Option<(u64, u64)>, at_least: u64, percent: u64) -> bool {
    growth.is_some_and(|(from, to)| {
        let rise = to - from;
        rise >= at_least && rise.saturating_mul(100) >= from.saturating_mul(percent)
    })
}

pub(super) fn judge(
    policy: &WatchPolicy,
    snapshot: ResourceSnapshot,
    trend: ResourceTrend,
    suspects: SuspectCounts,
    active_work: u64,
    samples: &VecDeque<Sample>,
) -> ResourceReport {
    let handles = floor_growth(samples, |sample| sample.handles);
    let threads = floor_growth(samples, |sample| sample.threads);
    let held = policy.persist_for;
    let mut evidence = Vec::new();

    if suspects.closed.lasting > 0 {
        evidence.push(format!(
            "{} sockets whose peer closed were still open after {held:?}",
            suspects.closed.lasting
        ));
    }
    if suspects.waiting.lasting > 0 {
        evidence.push(format!(
            "{} connections got no request for {held:?}",
            suspects.waiting.lasting
        ));
    }
    let doubled = grew_by(handles, 64, 100);
    let grew = grew_by(handles, 16, 25);
    if let Some((from, to)) = handles.filter(|_| grew) {
        evidence.push(format!(
            "handles that remain when work ends rose from {from} to {to}"
        ));
    }
    let leaking = !evidence.is_empty()
        && (suspects.closed.lasting > 0 || suspects.waiting.lasting > 0 || doubled);

    if suspects.half_closed.lasting > 0 {
        evidence.push(format!(
            "{} sockets whose peer stopped sending were still open after {held:?}",
            suspects.half_closed.lasting
        ));
    }
    if let Some((from, to)) = threads.filter(|_| grew_by(threads, 16, 50)) {
        evidence.push(format!(
            "threads that remain when work ends rose from {from} to {to}"
        ));
    }

    let verdict = if leaking {
        Verdict::Leaking
    } else if !evidence.is_empty() {
        Verdict::Suspect
    } else if let Some(reason) = why_unknown(policy, &snapshot, &trend) {
        evidence.push(reason);
        Verdict::Unknown
    } else {
        Verdict::Ok
    };
    evidence.push(load_line(policy, &snapshot, suspects, active_work));
    ResourceReport {
        verdict,
        evidence,
        next_command: (verdict != Verdict::Ok).then(|| policy.next_command.clone()),
        active_work,
        leaked_sockets: suspects.closed.lasting,
        leaked_waiting_connections: suspects.waiting.lasting,
        snapshot,
        trend,
    }
}

fn why_unknown(
    policy: &WatchPolicy,
    snapshot: &ResourceSnapshot,
    trend: &ResourceTrend,
) -> Option<String> {
    if snapshot.open_handles.value().is_none() {
        return Some("this process's handles cannot be read".to_owned());
    }
    if trend.watched < policy.persist_for {
        return Some(format!(
            "watched for {}s; a leak shows after {:?}",
            trend.watched.as_secs(),
            policy.persist_for
        ));
    }
    let sees_closed = matches!(snapshot.closed_peers, Reading::Value(_));
    (!sees_closed && trend.samples < MIN_SAMPLES).then(|| {
        "this host cannot report sockets whose peer closed, and there is not enough history to \
         judge growth"
            .to_owned()
    })
}

/// `436 sockets, 6 active requests, 218 peers closed`: handles next to the work
/// that should explain them.
fn load_line(
    policy: &WatchPolicy,
    snapshot: &ResourceSnapshot,
    suspects: SuspectCounts,
    active_work: u64,
) -> String {
    let work = &policy.work_name;
    let holding = match snapshot.handle_kinds {
        Reading::Value(kinds) => format!("{} sockets", kinds.sockets),
        Reading::Unsupported | Reading::Unavailable => {
            format!("{} handles", text(snapshot.open_handles))
        }
    };
    let closed = match snapshot.closed_peers {
        Reading::Value(_) => suspects.closed.now.to_string(),
        Reading::Unsupported => "unsupported".to_owned(),
        Reading::Unavailable => "unavailable".to_owned(),
    };
    format!("{holding}, {active_work} {work}, {closed} peers closed")
}

fn text<T: std::fmt::Display>(reading: Reading<T>) -> String {
    match reading {
        Reading::Value(value) => value.to_string(),
        Reading::Unsupported => "unsupported".to_owned(),
        Reading::Unavailable => "unavailable".to_owned(),
    }
}

fn mebibytes(reading: Reading<u64>) -> String {
    text(reading.map(|bytes| format!("{} MiB", bytes / (1024 * 1024))))
}

fn limit_text(limit: Option<u64>) -> String {
    limit.map_or_else(|| "none".to_owned(), |limit| limit.to_string())
}

impl ResourceReport {
    /// A few lines for a status command.
    pub fn to_text(&self) -> String {
        let snapshot = &self.snapshot;
        let mut out = format!("resources: {}", self.verdict.as_str().to_uppercase());
        for (index, line) in self.evidence.iter().enumerate() {
            let _ = write!(out, "{}{line}", if index == 0 { " - " } else { "; " });
        }
        let _ = write!(out, "\n  handles: {} open", text(snapshot.open_handles));
        match snapshot.handle_limit {
            Reading::Value(limit) => {
                let _ = write!(out, " of {}", limit_text(limit.soft));
                if let Reading::Value(percent) = snapshot.handle_percent_used() {
                    let _ = write!(out, " ({percent:.1}%)");
                }
            }
            Reading::Unsupported => out.push_str(" (this host has no limit to report)"),
            Reading::Unavailable => out.push_str(" (limit unavailable)"),
        }
        if let Reading::Value(kinds) = snapshot.handle_kinds {
            let _ = write!(
                out,
                ": {} sockets, {} pipes, {} files, {} other",
                kinds.sockets, kinds.pipes, kinds.files, kinds.other
            );
        }
        let trend = &self.trend;
        if let (Some(baseline), Some(peak)) = (trend.baseline_handles, trend.peak_handles) {
            let _ = write!(out, "\n  handle trend: {baseline} at start, {peak} peak");
            if let Some(rate) = trend.handles_per_hour {
                let _ = write!(out, ", {rate:+.0}/hour");
            }
            let _ = write!(out, ", watched {}s", trend.watched.as_secs());
        }
        let _ = write!(
            out,
            "\n  threads: {}, memory: {} (peak {}), CPU: {}, context switches: {}",
            text(snapshot.threads),
            mebibytes(snapshot.resident_bytes),
            mebibytes(snapshot.peak_resident_bytes),
            text(
                snapshot
                    .cpu_time
                    .map(|time| format!("{:.1}s", time.as_secs_f64()))
            ),
            text(snapshot.context_switches),
        );
        if let Some(next) = &self.next_command {
            let _ = write!(out, "\n  next: {next}");
        }
        out
    }

    /// One JSON object. A value the host cannot give is the string
    /// `"unsupported"` or `"unavailable"`, so it cannot be mistaken for zero.
    pub fn to_json(&self) -> String {
        let snapshot = &self.snapshot;
        let mut out = Object::new();
        out.raw("schema_version", "1");
        out.raw("pid", &snapshot.pid.to_string());
        out.string("verdict", self.verdict.as_str());
        let evidence: Vec<String> = self.evidence.iter().map(|line| quoted(line)).collect();
        out.raw("evidence", &format!("[{}]", evidence.join(",")));
        out.raw(
            "next_command",
            &self
                .next_command
                .as_deref()
                .map_or_else(|| "null".to_owned(), quoted),
        );
        out.raw("active_work", &self.active_work.to_string());
        out.raw("leaked_sockets", &self.leaked_sockets.to_string());
        out.raw(
            "leaked_waiting_connections",
            &self.leaked_waiting_connections.to_string(),
        );
        out.raw("handles", &self.handles_json());
        out.raw("trend", &trend_json(&self.trend));
        out.reading("threads", snapshot.threads);
        out.reading("resident_bytes", snapshot.resident_bytes);
        out.reading("peak_resident_bytes", snapshot.peak_resident_bytes);
        out.reading("cpu_ms", snapshot.cpu_time.map(|time| time.as_millis()));
        out.reading("context_switches", snapshot.context_switches);
        out.reading(
            "started_at_unix_ms",
            snapshot.started_at.map(|start| {
                start
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            }),
        );
        out.finish()
    }

    fn handles_json(&self) -> String {
        let snapshot = &self.snapshot;
        let mut out = Object::new();
        out.reading("open", snapshot.open_handles);
        let limit =
            |limit: Option<u64>| limit.map_or_else(|| "null".to_owned(), |limit| limit.to_string());
        out.reading(
            "soft_limit",
            snapshot.handle_limit.map(|all| limit(all.soft)),
        );
        out.reading(
            "hard_limit",
            snapshot.handle_limit.map(|all| limit(all.hard)),
        );
        out.reading(
            "percent_used",
            snapshot
                .handle_percent_used()
                .map(|percent| format!("{percent:.2}")),
        );
        let kinds = snapshot.handle_kinds;
        out.reading("sockets", kinds.map(|kinds| kinds.sockets));
        out.reading("pipes", kinds.map(|kinds| kinds.pipes));
        out.reading("files", kinds.map(|kinds| kinds.files));
        out.reading("other", kinds.map(|kinds| kinds.other));
        for (name, state) in [
            ("closed_peers", super::PeerState::Closed),
            ("half_closed_peers", super::PeerState::HalfClosed),
        ] {
            out.reading(
                name,
                snapshot.closed_peers.as_ref().map(|sockets| {
                    sockets
                        .iter()
                        .filter(|socket| socket.state == state)
                        .count()
                }),
            );
        }
        out.finish()
    }
}

fn trend_json(trend: &ResourceTrend) -> String {
    let whole = |value: Option<u64>| value.map_or_else(|| "null".to_owned(), |v| v.to_string());
    let rate = |value: Option<f64>| value.map_or_else(|| "null".to_owned(), |v| format!("{v:.1}"));
    let mut out = Object::new();
    out.raw("watched_ms", &trend.watched.as_millis().to_string());
    out.raw("samples", &trend.samples.to_string());
    out.raw("baseline_handles", &whole(trend.baseline_handles));
    out.raw("peak_handles", &whole(trend.peak_handles));
    out.raw("handles_per_hour", &rate(trend.handles_per_hour));
    out.raw(
        "baseline_resident_bytes",
        &whole(trend.baseline_resident_bytes),
    );
    out.raw(
        "resident_bytes_per_hour",
        &rate(trend.resident_bytes_per_hour),
    );
    out.finish()
}

/// Enough JSON for this one shape, so that the base crate needs no codec.
struct Object(String);

impl Object {
    fn new() -> Self {
        Self("{".to_owned())
    }

    fn raw(&mut self, key: &str, value: &str) {
        if self.0.len() > 1 {
            self.0.push(',');
        }
        let _ = write!(self.0, "{}:{value}", quoted(key));
    }

    fn string(&mut self, key: &str, value: &str) {
        self.raw(key, &quoted(value));
    }

    fn reading<T: std::fmt::Display>(&mut self, key: &str, value: Reading<T>) {
        match value {
            Reading::Value(value) => self.raw(key, &value.to_string()),
            Reading::Unsupported => self.string(key, "unsupported"),
            Reading::Unavailable => self.string(key, "unavailable"),
        }
    }

    fn finish(mut self) -> String {
        self.0.push('}');
        self.0
    }
}

fn quoted(value: &str) -> String {
    let mut out = String::from("\"");
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            control if control < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}
