//! Live attestation pipeline state and bounded, scrubbed stdout/stderr snapshots.
//!
//! Written atomically as JSON so a read-only host metrics agent can observe
//! active paired-worker sessions, their current pipeline stage, recent completions,
//! outbox delivery health, and a bounded tail of sanitized output without
//! touching build credentials or private source trees.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{unix_ms, OutcomeKind, Timing};

pub(crate) const LIVE_SNAPSHOT_ENV: &str = "SOLDR_ATTESTATION_LIVE_SNAPSHOT";
const MAX_OUTPUT_LINES: usize = 60;
const MAX_LINE_CHARS: usize = 240;
const MAX_RECENT: usize = 10;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Well inside the two minutes a host metrics agent treats a snapshot as live.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stage {
    Lock,
    Prepare,
    Command,
    Postprocess,
    Publish,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutputSnapshotLine {
    pub t_ms: u64,
    pub stream: String,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SessionContext<'a> {
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub args: &'a [String],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActiveSession {
    pub session: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<i64>,
    pub crate_name: Option<String>,
    pub target: Option<String>,
    pub stage: Stage,
    pub started_unix_ms: u64,
    pub stage_started_unix_ms: u64,
    pub lock_ms: Option<u64>,
    pub preparation_ms: Option<u64>,
    pub command_ms: Option<u64>,
    pub postprocessing_ms: Option<u64>,
    pub output_lines_total: u64,
    pub output_truncated: bool,
    pub output_tail: VecDeque<OutputSnapshotLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecentSession {
    pub session: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<i64>,
    pub crate_name: Option<String>,
    pub target: Option<String>,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_kind: Option<OutcomeKind>,
    pub started_unix_ms: u64,
    pub finished_unix_ms: u64,
    pub timing: Timing,
    pub output_lines_total: u64,
    pub output_truncated: bool,
    pub output_tail: Vec<OutputSnapshotLine>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PipelineHealth {
    pub stats_configured: bool,
    pub stats_origin: Option<String>,
    pub outbox_pending: usize,
    pub last_delivery_ok_unix_ms: Option<u64>,
    pub last_delivery_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LiveSnapshot {
    pub version: u8,
    pub worker: String,
    pub worker_version: String,
    pub observed_unix_ms: u64,
    /// Warm slots this worker allocates up to; absent when `--slots 0` turns them off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_limit: Option<u32>,
    pub pipeline: PipelineHealth,
    pub active: Vec<ActiveSession>,
    pub recent: Vec<RecentSession>,
}

struct TrackerState {
    pipeline: PipelineHealth,
    active: Vec<ActiveSession>,
    recent: VecDeque<RecentSession>,
    last_flush: Option<Instant>,
}

pub(crate) struct LiveTracker {
    path: PathBuf,
    world_readable: bool,
    worker: String,
    worker_version: String,
    slot_limit: Option<u32>,
    state: crate::platform::sync::Mutex<TrackerState>,
}

impl LiveTracker {
    pub(crate) fn new(root: &Path, slot_limit: Option<u32>) -> Arc<Self> {
        let env_path = std::env::var_os(LIVE_SNAPSHOT_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let world_readable = env_path.is_some();
        let path = env_path.unwrap_or_else(|| root.join("attestation-live.json"));
        let worker =
            kernal_api::platform::host::hostname().unwrap_or_else(|| "unknown".to_string());
        let tracker = Arc::new(Self {
            path,
            world_readable,
            worker,
            worker_version: env!("CARGO_PKG_VERSION").to_string(),
            slot_limit,
            state: crate::platform::sync::Mutex::new(TrackerState {
                pipeline: PipelineHealth::default(),
                active: Vec::new(),
                recent: VecDeque::new(),
                last_flush: None,
            }),
        });
        tracker.flush_now();
        tracker
    }

    #[cfg(test)]
    pub(crate) fn at_path(path: PathBuf, worker: &str, slot_limit: Option<u32>) -> Arc<Self> {
        Arc::new(Self {
            path,
            world_readable: false,
            worker: worker.to_string(),
            worker_version: env!("CARGO_PKG_VERSION").to_string(),
            slot_limit,
            state: crate::platform::sync::Mutex::new(TrackerState {
                pipeline: PipelineHealth::default(),
                active: Vec::new(),
                recent: VecDeque::new(),
                last_flush: None,
            }),
        })
    }

    pub(crate) fn begin_session(
        self: &Arc<Self>,
        session: &str,
        action: &str,
        context: SessionContext<'_>,
    ) -> ActiveSessionGuard {
        let now = unix_ms();
        let crate_name = extract_crate_name(context.args);
        let candidate = crate::cargo_front_door::cargo_target_triple(context.args, "");
        let target = crate::core::TargetTriple::from_triple(&candidate)
            .ok()
            .map(|triple| triple.triple());
        let snapshot = {
            let mut state = self.state.lock();
            state.active.retain(|item| item.session != session);
            state.active.push(ActiveSession {
                session: session.to_string(),
                action: action.to_string(),
                repo: context.repo,
                branch: context.branch,
                commit: context.commit,
                slot: None,
                crate_name,
                target,
                stage: Stage::Lock,
                started_unix_ms: now,
                stage_started_unix_ms: now,
                lock_ms: None,
                preparation_ms: None,
                command_ms: None,
                postprocessing_ms: None,
                output_lines_total: 0,
                output_truncated: false,
                output_tail: VecDeque::with_capacity(MAX_OUTPUT_LINES),
            });
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
        ActiveSessionGuard {
            tracker: Arc::clone(self),
            session: session.to_string(),
            completed: false,
        }
    }

    pub(crate) fn set_slot(&self, session: &str, slot: i64) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            let Some(item) = state.active.iter_mut().find(|item| item.session == session) else {
                return;
            };
            item.slot = Some(slot);
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    pub(crate) fn set_stage(&self, session: &str, stage: Stage, previous_stage_ms: Option<u64>) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            let Some(item) = state.active.iter_mut().find(|item| item.session == session) else {
                return;
            };
            if let Some(elapsed) = previous_stage_ms {
                match item.stage {
                    Stage::Lock => item.lock_ms = Some(elapsed),
                    Stage::Prepare => item.preparation_ms = Some(elapsed),
                    Stage::Command => item.command_ms = Some(elapsed),
                    Stage::Postprocess => item.postprocessing_ms = Some(elapsed),
                    Stage::Publish => {}
                }
            }
            item.stage = stage;
            item.stage_started_unix_ms = now;
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    pub(crate) fn push_output(
        &self,
        session: &str,
        is_stderr: bool,
        elapsed_ms: u64,
        raw_line: &[u8],
    ) {
        let text = sanitize_output_line(raw_line);
        if text.is_empty() {
            return;
        }
        let stream = if is_stderr { "stderr" } else { "stdout" }.to_string();
        let now_instant = Instant::now();
        let maybe_snapshot = {
            let mut state = self.state.lock();
            let Some(item) = state.active.iter_mut().find(|item| item.session == session) else {
                return;
            };
            item.output_lines_total = item.output_lines_total.saturating_add(1);
            if item.output_tail.len() >= MAX_OUTPUT_LINES {
                item.output_tail.pop_front();
                item.output_truncated = true;
            }
            item.output_tail.push_back(OutputSnapshotLine {
                t_ms: elapsed_ms,
                stream,
                text,
            });
            let due = state
                .last_flush
                .is_none_or(|last| now_instant.duration_since(last) >= FLUSH_INTERVAL);
            if due {
                state.last_flush = Some(now_instant);
                Some(self.snapshot_locked(&state, unix_ms()))
            } else {
                None
            }
        };
        if let Some(snapshot) = maybe_snapshot {
            self.write_snapshot(&snapshot);
        }
    }

    pub(crate) fn finish_session(
        &self,
        session: &str,
        exit_code: i32,
        outcome_kind: OutcomeKind,
        timing: &Timing,
    ) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            let Some(pos) = state.active.iter().position(|item| item.session == session) else {
                return;
            };
            let active = state.active.remove(pos);
            let recent = RecentSession {
                session: active.session,
                action: active.action,
                repo: active.repo,
                branch: active.branch,
                commit: active.commit,
                slot: active.slot,
                crate_name: active.crate_name,
                target: active.target,
                exit_code,
                outcome_kind: Some(outcome_kind),
                started_unix_ms: timing.started_unix_ms,
                finished_unix_ms: now,
                timing: timing.clone(),
                output_lines_total: active.output_lines_total,
                output_truncated: active.output_truncated,
                output_tail: active.output_tail.into_iter().collect(),
            };
            if state.recent.len() >= MAX_RECENT {
                state.recent.pop_back();
            }
            state.recent.push_front(recent);
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    pub(crate) fn abort_session(&self, session: &str, reason: Option<&str>) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            let Some(pos) = state.active.iter().position(|item| item.session == session) else {
                return;
            };
            let mut active = state.active.remove(pos);
            if let Some(reason) = reason {
                let text = sanitize_output_line(reason.as_bytes());
                if !text.is_empty() {
                    active.output_lines_total = active.output_lines_total.saturating_add(1);
                    if active.output_tail.len() >= MAX_OUTPUT_LINES {
                        active.output_tail.pop_front();
                        active.output_truncated = true;
                    }
                    active.output_tail.push_back(OutputSnapshotLine {
                        t_ms: now.saturating_sub(active.started_unix_ms),
                        stream: "stderr".to_string(),
                        text,
                    });
                }
            }
            let worker_ms = now.saturating_sub(active.started_unix_ms);
            let recent = RecentSession {
                session: active.session,
                action: active.action,
                repo: active.repo,
                branch: active.branch,
                commit: active.commit,
                slot: active.slot,
                crate_name: active.crate_name,
                target: active.target,
                exit_code: 1,
                outcome_kind: Some(OutcomeKind::WorkerFault),
                started_unix_ms: active.started_unix_ms,
                finished_unix_ms: now,
                timing: Timing {
                    version: 1,
                    started_unix_ms: active.started_unix_ms,
                    lock_ms: active.lock_ms.unwrap_or(0),
                    preparation_ms: active.preparation_ms.unwrap_or(0),
                    command_ms: active.command_ms.unwrap_or(0),
                    postprocessing_ms: active.postprocessing_ms.unwrap_or(0),
                    worker_ms,
                    publication_ms: Some(0),
                },
                output_lines_total: active.output_lines_total,
                output_truncated: active.output_truncated,
                output_tail: active.output_tail.into_iter().collect(),
            };
            if state.recent.len() >= MAX_RECENT {
                state.recent.pop_back();
            }
            state.recent.push_front(recent);
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    pub(crate) fn update_pipeline(&self, update: impl FnOnce(&mut PipelineHealth)) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            update(&mut state.pipeline);
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    /// Rewrite the snapshot on a fixed interval so an idle worker's file stays current.
    pub(crate) fn start_heartbeat(self: &Arc<Self>) {
        let tracker = Arc::clone(self);
        kernal_api::rt::tokio::spawn(async move {
            let mut interval = kernal_api::rt::tokio::time::interval(HEARTBEAT_INTERVAL);
            interval
                .set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                tracker.flush_now();
            }
        });
    }

    pub(crate) fn flush_now(&self) {
        let now = unix_ms();
        let snapshot = {
            let mut state = self.state.lock();
            state.last_flush = Some(Instant::now());
            self.snapshot_locked(&state, now)
        };
        self.write_snapshot(&snapshot);
    }

    fn snapshot_locked(&self, state: &TrackerState, now: u64) -> LiveSnapshot {
        LiveSnapshot {
            version: 1,
            worker: self.worker.clone(),
            worker_version: self.worker_version.clone(),
            observed_unix_ms: now,
            slot_limit: self.slot_limit,
            pipeline: state.pipeline.clone(),
            active: state.active.clone(),
            recent: state.recent.iter().cloned().collect(),
        }
    }

    fn write_snapshot(&self, snapshot: &LiveSnapshot) {
        if let Err(error) = write_snapshot_atomic(&self.path, snapshot, self.world_readable) {
            kernal_api::log::tracing::debug!(%error, path = %self.path.display(), "could not write live attestation snapshot");
        }
    }
}

pub(crate) struct ActiveSessionGuard {
    tracker: Arc<LiveTracker>,
    session: String,
    completed: bool,
}

impl ActiveSessionGuard {
    pub(crate) fn finish(mut self, exit_code: i32, outcome_kind: OutcomeKind, timing: &Timing) {
        self.completed = true;
        self.tracker
            .finish_session(&self.session, exit_code, outcome_kind, timing);
    }

    pub(crate) fn fail(mut self, reason: &str) {
        self.completed = true;
        self.tracker.abort_session(&self.session, Some(reason));
    }
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.tracker.abort_session(&self.session, None);
        }
    }
}

fn write_snapshot_atomic(
    path: &Path,
    snapshot: &LiveSnapshot,
    world_readable: bool,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("live snapshot path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut temp = kernal_api::fs::TemporaryFile::new_in(parent)?;
    serde_json::to_writer(&mut temp, snapshot)?;
    temp.write_all(b"\n")?;
    temp.flush()?;
    if world_readable {
        let _ = crate::platform::fs::permissions::restore_mode(temp.path(), Some(0o644));
    }
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn extract_crate_name(args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        let candidate = if arg == "-p" || arg == "--package" {
            index += 1;
            args.get(index).map(String::as_str)
        } else {
            arg.strip_prefix("--package=")
                .or_else(|| arg.strip_prefix("-p="))
        };
        if let Some(name) = candidate {
            if valid_crate_name(name) {
                return Some(name.to_string());
            }
        }
        index += 1;
    }
    None
}

fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(crate) fn sanitize_output_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let stripped = strip_ansi_and_controls(&text);
    let trimmed = stripped.trim_end();
    if trimmed.is_empty() {
        return String::new();
    }
    let scrubbed = scrub_secrets(trimmed);
    truncate_chars(&scrubbed, MAX_LINE_CHARS)
}

fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' || (next == '\x1b' && chars.peek().copied() == Some('\\'))
                        {
                            if next == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn scrub_secrets(line: &str) -> String {
    if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
        return "[REDACTED PRIVATE KEY]".to_string();
    }
    let mut result = String::with_capacity(line.len());
    let mut redact_next = false;
    for (idx, token) in line.split_whitespace().enumerate() {
        if idx > 0 {
            result.push(' ');
        }
        let lower = token.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" || lower == "authorization:" {
            result.push_str(token);
            redact_next = true;
            continue;
        }
        if redact_next {
            result.push_str("[REDACTED]");
            redact_next = false;
            continue;
        }
        if let Some((key, _)) = token.split_once('=') {
            let key_upper = key.to_ascii_uppercase();
            if key_upper.contains("TOKEN")
                || key_upper.contains("SECRET")
                || key_upper.contains("PASSWORD")
                || key_upper.contains("API_KEY")
                || key_upper.contains("PRIVATE_KEY")
                || key_upper.contains("GRANT_KEY")
            {
                result.push_str(key);
                result.push_str("=[REDACTED]");
                continue;
            }
        }
        if looks_like_secret_token(token) {
            result.push_str("[REDACTED]");
        } else {
            result.push_str(token);
        }
    }
    result
}

fn looks_like_secret_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|ch: char| {
        matches!(
            ch,
            '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']' | '{' | '}'
        )
    });
    const PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "sk-",
        "AKIA",
        "ASIA",
        "eyJ",
    ];
    PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix) && trimmed.len() >= prefix.len() + 8)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn sanitize_origin(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.is_empty() || host_port.len() > 110 {
        return None;
    }
    Some(format!("{scheme}://{host_port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_ansi_and_redacts_secrets() {
        let raw = b"\x1b[32mCompiling\x1b[0m foo with Authorization: Bearer supersecret123456789 and SOLDR_ATTESTATION_WRITE_TOKEN=abcdef123456 ghp_1234567890abcdef\n";
        let clean = sanitize_output_line(raw);
        assert!(clean.contains("Compiling foo"));
        assert!(!clean.contains("supersecret123456789"));
        assert!(!clean.contains("abcdef123456"));
        assert!(!clean.contains("ghp_1234567890abcdef"));
        assert!(clean.contains("SOLDR_ATTESTATION_WRITE_TOKEN=[REDACTED]"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn live_tracker_transitions_stages_tails_output_and_moves_to_recent() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let snapshot_path = scratch.path().join("live.json");
        let tracker = LiveTracker::at_path(snapshot_path.clone(), "dell-fsx3mn2", Some(29));
        let session = "a".repeat(32);
        let guard = tracker.begin_session(
            &session,
            "cargo-clippy",
            SessionContext {
                repo: Some("forge-ci/soldr".into()),
                branch: Some("feat/58".into()),
                commit: Some("c".repeat(40)),
                args: &[
                    "-p".into(),
                    "soldr-cli".into(),
                    "--target".into(),
                    "x86_64-unknown-linux-gnu".into(),
                ],
            },
        );

        let snap: LiveSnapshot =
            serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].stage, Stage::Lock);
        assert_eq!(snap.active[0].crate_name.as_deref(), Some("soldr-cli"));
        assert_eq!(
            snap.active[0].target.as_deref(),
            Some("x86_64-unknown-linux-gnu")
        );

        tracker.set_stage(&session, Stage::Prepare, Some(12));
        tracker.set_stage(&session, Stage::Command, Some(45));
        for idx in 0..75 {
            tracker.push_output(
                &session,
                idx % 2 == 1,
                idx * 10,
                format!("line {idx}\n").as_bytes(),
            );
        }
        tracker.set_stage(&session, Stage::Postprocess, Some(300));
        tracker.set_stage(&session, Stage::Publish, Some(15));

        let mid: LiveSnapshot = serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
        assert_eq!(mid.active[0].stage, Stage::Publish);
        assert_eq!(mid.active[0].lock_ms, Some(12));
        assert_eq!(mid.active[0].preparation_ms, Some(45));
        assert_eq!(mid.active[0].command_ms, Some(300));
        assert_eq!(mid.active[0].postprocessing_ms, Some(15));
        assert_eq!(mid.active[0].output_lines_total, 75);
        assert!(mid.active[0].output_truncated);
        assert_eq!(mid.active[0].output_tail.len(), MAX_OUTPUT_LINES);
        assert_eq!(mid.active[0].output_tail.back().unwrap().text, "line 74");

        let timing = Timing {
            version: 1,
            started_unix_ms: 1000,
            lock_ms: 12,
            preparation_ms: 45,
            command_ms: 300,
            postprocessing_ms: 15,
            worker_ms: 372,
            publication_ms: Some(8),
        };
        guard.finish(0, OutcomeKind::Ok, &timing);

        let done: LiveSnapshot =
            serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
        assert!(done.active.is_empty());
        assert_eq!(done.recent.len(), 1);
        assert_eq!(done.recent[0].session, session);
        assert_eq!(done.recent[0].exit_code, 0);
        assert_eq!(done.recent[0].outcome_kind, Some(OutcomeKind::Ok));
        assert_eq!(done.recent[0].output_tail.len(), MAX_OUTPUT_LINES);
        assert_eq!(done.slot_limit, Some(29));
    }

    #[test]
    fn live_tracker_guard_cleans_up_aborted_session() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let snapshot_path = scratch.path().join("live.json");
        let tracker = LiveTracker::at_path(snapshot_path.clone(), "dell-jw22zc3", None);
        let session = "b".repeat(32);
        {
            let guard = tracker.begin_session(&session, "build", SessionContext::default());
            guard.fail("build lease timed out");
        }
        let written = fs::read(&snapshot_path).unwrap();
        assert!(!String::from_utf8_lossy(&written).contains("slot_limit"));
        let done: LiveSnapshot = serde_json::from_slice(&written).unwrap();
        assert!(done.active.is_empty());
        assert_eq!(done.recent.len(), 1);
        assert_eq!(done.recent[0].exit_code, 1);
        assert_eq!(done.recent[0].outcome_kind, Some(OutcomeKind::WorkerFault));
        assert_eq!(
            done.recent[0].output_tail.last().unwrap().text,
            "build lease timed out"
        );
    }
}
