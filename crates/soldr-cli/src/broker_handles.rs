//! Open and leaked handles of the broker and its daemons: the lines that
//! `status` shows, and the `soldr broker leaks` check for a CI job.
//!
//! The check counts leaked handles, not growth. Open handles are never zero,
//! and other builds may use the same daemon while it runs. Every process
//! reports the handles that would be leaked if they stayed as they are; the
//! ones that stay for the whole grace period are leaked.

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use prost::Message as _;
use running_process::broker::protocol::AdminReply;

use crate::broker_control_transport::with_service_override;
use crate::core::wire::proto::{WireHandleReport, WireHandleSuspect};
use crate::core::{SoldrError, SoldrPaths};
use crate::daemon::client::{self, ClientError};
use crate::daemon::handle_leak::{describe_suspects, report, HANDLE_LEAK_EXIT_CODE};
use crate::exit_guard;

/// Exit status when a process could not be checked completely.
const UNCHECKED_EXIT_CODE: i32 = 3;
const POLL: Duration = Duration::from_secs(1);

/// Add this broker's handles to a status reply that running-process rendered.
pub(crate) async fn add_to_status_reply(payload: Vec<u8>, json: bool) -> io::Result<Vec<u8>> {
    // It looks at every open descriptor.
    let handles = kernal_api::rt::tokio::task::spawn_blocking(report)
        .await
        .map_err(io::Error::other)?;
    extend_status_reply(&payload, json, &handles)
}

fn extend_status_reply(
    payload: &[u8],
    json: bool,
    handles: &WireHandleReport,
) -> io::Result<Vec<u8>> {
    let mut reply = AdminReply::decode(payload).map_err(io::Error::other)?;
    if json {
        let mut body: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(&reply.body)?;
        body.insert("handles".to_owned(), serde_json::to_value(handles)?);
        body.insert("resources".to_owned(), resources_json(Some(handles)));
        reply.body = serde_json::Value::Object(body).to_string();
    } else {
        if !reply.body.ends_with('\n') {
            reply.body.push('\n');
        }
        reply.body.push_str(&status_text(Some(handles)));
        reply.body.push('\n');
    }
    Ok(reply.encode_to_vec())
}

fn count(value: Option<u64>, absent: &str) -> String {
    value.map_or_else(|| absent.to_owned(), |value| value.to_string())
}

/// What both `status` commands print: the process's own verdict with its
/// evidence, or one line when it has none to give.
pub(crate) fn status_text(handles: Option<&WireHandleReport>) -> String {
    let Some(handles) = handles else {
        return "handles: unknown (this version does not report them)".to_owned();
    };
    if let Some(text) = &handles.resources_text {
        return text.clone();
    }
    let leaks = if handles.leaked > 0 {
        format!("HANDLE LEAK DETECTED!!! {} leaked", handles.leaked)
    } else if handles.sees_closed_peers {
        "0 leaked".to_owned()
    } else {
        "0 idle sessions leaked (this host cannot report closed peers)".to_owned()
    };
    format!(
        "handles: {} open (limit {}), {leaks}",
        count(handles.open, "unknown"),
        count(handles.soft_limit, "none")
    )
}

/// The process's own report, or `null` when it has none.
pub(crate) fn resources_json(handles: Option<&WireHandleReport>) -> serde_json::Value {
    handles
        .and_then(|handles| handles.resources_json.as_deref())
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// The same facts for `soldr daemon status --json`.
pub(crate) fn status_json(handles: &WireHandleReport) -> serde_json::Value {
    serde_json::json!({
        "open": handles.open,
        "soft_limit": handles.soft_limit,
        "leaked": handles.leaked,
        "sees_closed_peers": handles.sees_closed_peers,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Service {
    Broker,
    Daemon,
}

impl Service {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Broker => "soldr broker",
            Self::Daemon => "soldr-daemon",
        }
    }
}

/// One process. The generation tells a reused pid apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ProcessKey {
    service: Service,
    pid: u32,
    generation: u64,
}

/// Why a process was not checked, or not completely.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum Unchecked {
    #[error("its version does not report handles")]
    NotReported,
    #[error("it did not answer: {0}")]
    NoAnswer(String),
    #[error("this host cannot report sockets whose peer closed")]
    ClosedPeersHidden,
}

/// What one process answered, or why it did not.
#[derive(Debug, Clone)]
struct Observed {
    key: ProcessKey,
    handles: Result<WireHandleReport, Unchecked>,
}

impl Observed {
    fn suspects(&self) -> impl Iterator<Item = WireHandleSuspect> + '_ {
        self.handles
            .iter()
            .flat_map(|handles| handles.suspects.iter().copied())
    }
}

fn reported(handles: Option<WireHandleReport>) -> Result<WireHandleReport, Unchecked> {
    handles.ok_or(Unchecked::NotReported)
}

/// Ask the broker and each daemon it routes to. Empty when no broker runs.
fn observe() -> Result<Vec<Observed>, SoldrError> {
    let socket = crate::broker_cmd::broker_control_socket_path()?;
    let Some(snapshot) = crate::broker_cmd::broker_status_snapshot(&socket, "leaks")? else {
        return Ok(Vec::new());
    };
    let mut observed = vec![Observed {
        key: ProcessKey {
            service: Service::Broker,
            pid: snapshot.nonzero_broker_pid().unwrap_or_default(),
            generation: 0,
        },
        handles: reported(snapshot.handles),
    }];
    let paths = SoldrPaths::new()?;
    for route in snapshot.backends {
        let status = with_service_override(&route.service_name, || client::status_for(&paths));
        let (pid, generation, handles) = match status {
            Ok(status) => (
                status.pid,
                status.generation,
                reported(status.handles.map(|handles| *handles)),
            ),
            // It ended since the broker listed it, and its handles with it.
            Err(ClientError::NotRunning) => continue,
            Err(error) => (route.pid, 0, Err(Unchecked::NoAnswer(format!("{error:?}")))),
        };
        observed.push(Observed {
            key: ProcessKey {
                service: Service::Daemon,
                pid,
                generation,
            },
            handles,
        });
    }
    Ok(observed)
}

/// A restarted broker lists a daemon only after someone asked for it. Asking
/// starts nothing, and it does not matter here whether one answers.
fn let_broker_find_own_daemon() -> Result<(), SoldrError> {
    let paths = SoldrPaths::new()?;
    if let Ok(service) = crate::foreign_generation_owner::resolve_session_service_name() {
        let _ = with_service_override(&service, || client::status_for(&paths));
    }
    Ok(())
}

/// The suspects that every look so far has seen, per process.
struct Persistent(HashMap<ProcessKey, HashSet<WireHandleSuspect>>);

impl Persistent {
    fn first(observed: &[Observed]) -> Self {
        Self(
            observed
                .iter()
                .map(|process| (process.key, process.suspects().collect()))
                .collect(),
        )
    }

    /// A process that started later was not watched for the whole grace period,
    /// so nothing of it counts.
    fn keep_seen_in(&mut self, observed: &[Observed]) {
        let mut latest = Self::first(observed).0;
        for (key, suspects) in &mut self.0 {
            let now = latest.remove(key).unwrap_or_default();
            suspects.retain(|suspect| now.contains(suspect));
        }
    }

    fn is_empty(&self) -> bool {
        self.0.values().all(HashSet::is_empty)
    }

    fn of(&self, key: ProcessKey) -> Vec<WireHandleSuspect> {
        self.0.get(&key).into_iter().flatten().copied().collect()
    }
}

/// Look until no suspect is left, or until the grace period is over.
fn watch(
    grace: Duration,
    poll: Duration,
    mut look: impl FnMut() -> Result<Vec<Observed>, SoldrError>,
) -> Result<(Vec<Observed>, Persistent), SoldrError> {
    let deadline = Instant::now() + grace;
    let mut observed = look()?;
    let mut persistent = Persistent::first(&observed);
    while !persistent.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(poll));
        observed = look()?;
        persistent.keep_seen_in(&observed);
    }
    Ok((observed, persistent))
}

#[derive(Debug, serde::Serialize)]
struct ProcessRow {
    service: Service,
    pid: u32,
    open: Option<u64>,
    soft_limit: Option<u64>,
    leaked: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    unchecked: Option<String>,
}

fn row(process: &Observed, leaked: usize) -> ProcessRow {
    let handles = process.handles.as_ref();
    ProcessRow {
        service: process.key.service,
        pid: process.key.pid,
        open: handles.ok().and_then(|handles| handles.open),
        soft_limit: handles.ok().and_then(|handles| handles.soft_limit),
        leaked,
        unchecked: match handles {
            Err(reason) => Some(reason.to_string()),
            Ok(handles) if !handles.sees_closed_peers => {
                Some(Unchecked::ClosedPeersHidden.to_string())
            }
            Ok(_) => None,
        },
    }
}

fn exit_code(rows: &[ProcessRow]) -> i32 {
    if rows.iter().any(|row| row.leaked > 0) {
        HANDLE_LEAK_EXIT_CODE
    } else if rows.iter().any(|row| row.unchecked.is_some()) {
        UNCHECKED_EXIT_CODE
    } else {
        0
    }
}

pub(crate) fn run_broker_leaks(grace_secs: u64, json: bool) -> Result<(), SoldrError> {
    let_broker_find_own_daemon()?;
    let (observed, persistent) = watch(Duration::from_secs(grace_secs), POLL, observe)?;
    let rows: Vec<ProcessRow> = observed
        .iter()
        .map(|process| row(process, persistent.of(process.key).len()))
        .collect();
    for process in &observed {
        let leaked = persistent.of(process.key);
        if !leaked.is_empty() {
            eprintln!(
                "HANDLE LEAK DETECTED!!! {} pid {}: {} still open after {grace_secs}s; \
                 this is a soldr bug",
                process.key.service.as_str(),
                process.key.pid,
                describe_suspects(&leaked)
            );
        }
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "schema_version": 1,
                "running": !rows.is_empty(),
                "leaked": rows.iter().map(|row| row.leaked).sum::<usize>(),
                "complete": rows.iter().all(|row| row.unchecked.is_none()),
                "processes": rows,
            })
        );
    } else {
        print_rows(&rows);
    }
    match exit_code(&rows) {
        0 => Ok(()),
        code => {
            exit_guard::mark_spoke();
            exit_guard::guarded_exit(code)
        }
    }
}

fn print_rows(rows: &[ProcessRow]) {
    if rows.is_empty() {
        println!("soldr broker: not running (no handles to check)");
    }
    for row in rows {
        println!(
            "{} pid {}: {} leaked, {} open (limit {})",
            row.service.as_str(),
            row.pid,
            row.leaked,
            count(row.open, "unknown"),
            count(row.soft_limit, "none")
        );
        if let Some(reason) = &row.unchecked {
            println!("  NOT FULLY CHECKED: {reason}");
        }
    }
}

#[cfg(test)]
#[path = "broker_handles_tests.rs"]
mod tests;
