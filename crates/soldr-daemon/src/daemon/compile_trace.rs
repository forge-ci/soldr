//! Per-phase compile tracing for soldr-981 diagnosis.
//!
//! When the `SOLDR_DAEMON_TRACE` env var points to a writable file
//! path, every call to [`record`] appends a single JSONL line with
//! the phase name, elapsed microseconds, and the compile identifier
//! that produced it. Off by default — zero cost when the env var is
//! unset (one atomic-bool read per call).
//!
//! Output format (one JSON object per line):
//! ```jsonl
//! {"ts_ns":<u128>, "phase":"<name>", "micros":<u64>, "compile_id":"<str>"}
//! ```
//!
//! Loaded by `bench/parse_compile_trace.py` (or any JSONL reader) for
//! per-phase p50/p99/total analysis.

use crate::line_appender::{LineAppender, Sink};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static TRACE: OnceLock<Option<(PathBuf, LineAppender)>> = OnceLock::new();

/// Opens the trace file on the first line and keeps it open. Runs on the
/// writer thread, so a stalled disk never blocks a compile (soldr#5255).
fn trace_sink() -> Sink {
    let mut file: Option<std::io::Result<std::fs::File>> = None;
    Box::new(
        move |path, line| match file.get_or_insert_with(|| open(path)) {
            Ok(file) => file.write_all(line),
            Err(_) => Ok(()),
        },
    )
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let opened = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    match &opened {
        // One-line startup confirmation so the harness can verify
        // the daemon process actually picked up the env var.
        Ok(_) => eprintln!(
            "soldr-daemon: SOLDR_DAEMON_TRACE active, writing to {}",
            path.display()
        ),
        Err(e) => eprintln!(
            "soldr-daemon: SOLDR_DAEMON_TRACE set to {} but open failed: {e}",
            path.display()
        ),
    }
    opened
}

fn init() -> Option<(PathBuf, LineAppender)> {
    let path = PathBuf::from(soldr_core::core::EnvKey::SoldrDaemonTrace.get_os()?);
    match LineAppender::start("soldr-compile-trace", trace_sink()) {
        Ok(writer) => Some((path, writer)),
        Err(e) => {
            eprintln!("soldr-daemon: could not start the trace writer: {e}");
            None
        }
    }
}

fn writer() -> Option<&'static (PathBuf, LineAppender)> {
    TRACE.get_or_init(init).as_ref()
}

/// Write out queued trace lines before the daemon exits.
pub(crate) async fn flush() {
    if let Some(Some((_, writer))) = TRACE.get() {
        writer.flush().await;
    }
}

/// Queue a single phase-record line for the trace file. No-op when
/// `SOLDR_DAEMON_TRACE` is unset. The trace file is diagnostic-only and must
/// never block compile work: write errors are ignored, and a full queue drops
/// the line and counts it.
pub fn record(phase: &str, micros: u64, compile_id: &str) {
    let Some((path, writer)) = writer() else {
        return;
    };
    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let line = format!(
        r#"{{"ts_ns":{ts_ns},"phase":"{}","micros":{micros},"compile_id":"{}"}}{nl}"#,
        escape(phase),
        escape(compile_id),
        nl = "\n",
    );
    writer.append(path, line.into_bytes());
}

fn escape(s: &str) -> String {
    // Tight enough escape for our phase names and content-addressed
    // compile ids. Both come from internal call sites; we don't need
    // a full JSON encoder for this.
    s.replace('\\', r"\\").replace('"', r#"\""#)
}

/// Convenience RAII guard. Construct with the phase name; records the
/// elapsed micros on drop. Use when the phase is a single scope.
pub struct Phase<'a> {
    name: &'a str,
    compile_id: &'a str,
    start: std::time::Instant,
}

impl<'a> Phase<'a> {
    pub fn start(name: &'a str, compile_id: &'a str) -> Self {
        Self {
            name,
            compile_id,
            start: std::time::Instant::now(),
        }
    }
}

impl Drop for Phase<'_> {
    fn drop(&mut self) {
        let micros = self.start.elapsed().as_micros() as u64;
        record(self.name, micros, self.compile_id);
    }
}
