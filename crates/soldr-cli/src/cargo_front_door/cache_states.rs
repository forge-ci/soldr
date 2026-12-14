//! soldr#2302 — surface compile-cache HIT/MISS in the build stream, plus a
//! one-line automatic cache-stats summary at the build tail.
//!
//! # Two surfaces
//!
//! - **Per-unit lines.** While cargo builds, a background thread tails the
//!   embedded zccache compile journal (`compile_journal.jsonl`) from the byte
//!   offset captured at build start and prints a `soldr[cache] <crate> [HIT!]`
//!   / `[MISS]` line as each compile resolves — or `[NC]` when zccache
//!   refused the compile by design rather than failing to serve it — so you
//!   can watch the cache kick in and see *for what*. This is the achievable
//!   form of "annotate the Compiling/Checking line": cargo prints
//!   `Compiling X` *before* rustc runs, so the outcome is not yet known at
//!   that point — the honest signal is a soldr-owned line emitted once the
//!   compile resolves.
//! - **Stats summary.** At the tail, one line reports hits/misses/hit-rate and
//!   the time the cache saved, read from the session baseline-diff stats (not
//!   the journal), so it is precisely scoped to this build. The stats file is
//!   fixed-name and shared by every invocation, so it is keyed to the session
//!   that wrote it: a file from an earlier build prints
//!   `no stats for this session` instead of the previous build's numbers
//!   (soldr#3540).
//!
//! # Correlation
//!
//! Embedded compiles are journaled in the *ephemeral* shape: the `session_id`
//! field is always `null` and there is no `crate_name` field (the name is
//! derived from `--crate-name` in `args`). The journal is daemon-wide, so the
//! only correlation available is the **byte-offset window** from build start
//! to end, and that window also holds every other build sharing the daemon: a
//! second repository on a dev box, or `soldr ci-test`'s Dylint stages running
//! beside `nextest-compile`. Left unfiltered those foreign lines made the
//! per-unit stream disagree with the build-scoped summary, which read as the
//! summary miscounting (soldr#3143). Each record's rustc `--out-dir` lies under
//! the target directory of the build that ran it, so lines are scoped to this
//! build's target root -- see [`BuildScope`] and [`ScopedLines`] for why a
//! wrong resolution can delay a line but never hide one.
//!
//! # Color on CI (deliberate)
//!
//! Unlike the dim log-paths summary (which used to never colorize under
//! GitHub Actions), the HIT/MISS annotations *do* colorize on CI: a GitHub
//! Actions log renders ANSI, and green/yellow is the whole point of the
//! feature there. That soldr#2302 carve-out became the general rule in
//! soldr#3437 — see [`crate::color_choice`] — which is why every surface now
//! resolves color the same way.
//!
//! Lives in its own file so `cargo_front_door/mod.rs` does not grow further
//! (house style, post-#339).

use std::io::{IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::CargoCachePlan;
use soldr_platform::sync::Mutex;

use super::cache_annotations::{emit, CacheLineSink, CacheStateTailStart};
use crate::color_choice::{paint, DIM, GREEN, YELLOW};
use crate::core::SoldrPaths;
use crate::daemon::protocol::BuildCacheSummary;

/// `--no-cache-states` / `SOLDR_NO_CACHE_STATES=1` opt-out, following the
/// `SOLDR_NO_*` convention (`SOLDR_NO_LOG_SUMMARY`, `SOLDR_NO_TRAMPOLINE`).
pub(crate) const NO_CACHE_STATES_ENV_VAR: &str = "SOLDR_NO_CACHE_STATES";

/// How often the tail thread re-reads the journal for new records.
const TAIL_POLL: Duration = Duration::from_millis(100);

/// Whether the cache-states surfaces are enabled for this run.
///
/// On unless explicitly disabled. Unlike the elapsed-seconds prefix
/// (`should_timestamp`), a per-unit HIT/MISS line does not fight cargo's
/// progress redraw, so there is no reason to default it off on a terminal — the
/// user asked to *see* the cache work. Being on for both TTY and non-TTY also
/// means the CI log the feature is validated on always carries the signal.
pub(crate) fn enabled() -> bool {
    // soldr#4005: porcelain stays silent on stderr; the run log keeps it all.
    !super::env_flag_truthy(NO_CACHE_STATES_ENV_VAR)
        && !crate::cargo_front_door::porcelain::enabled()
}

/// The one-line automatic cache-stats summary, or `None` when nothing cacheable
/// resolved this build (so a cache-disabled or empty session prints nothing).
///
/// Pure so it is unit-asserted directly without capturing stderr.
pub(crate) fn cache_stats_message(summary: &BuildCacheSummary, use_color: bool) -> Option<String> {
    let decided = summary.hits + summary.misses;
    if decided == 0 {
        return None;
    }
    let rate = (summary.hits as f64 / decided as f64) * 100.0;
    let hits = paint(&format!("{} HIT", summary.hits), GREEN, use_color);
    let misses = paint(&format!("{} MISS", summary.misses), YELLOW, use_color);
    let saved = summary.time_saved_ms as f64 / 1000.0;
    Some(format!(
        "soldr: cache {hits}, {misses} ({rate:.0}% hit rate, saved {saved:.1}s)"
    ))
}

/// The build-scoped cache summary reader lives in `cache_stats_file` (per-file
/// line ceiling); re-exported here beside the annotations that consume it.
pub(crate) use super::cache_stats_file::{read_build_cache_summary, SessionStatsRead};

/// Start the live per-unit tail for a cache-enabled build. Returns `None`
/// (printing nothing) for a `--no-cache` run with no session or when the
/// surface is disabled — so the front door integrates in one line.
///
/// `porcelain` selects the sink: a machine-readable run defers every
/// annotation into the returned buffer instead of writing it to stderr.
pub(crate) fn start_tail(
    cache_plan: &CargoCachePlan,
    paths: &SoldrPaths,
    journal_start_offset: u64,
    args: &[String],
    porcelain: bool,
) -> Option<CacheStateTailStart> {
    // soldr#4018: a verb that compiles nothing (fmt, tree, metadata) would
    // only relay other builds' records from the shared journal.
    if !super::cargo_args_are_cacheable(args) {
        return None;
    }
    cache_plan.zccache_session()?;
    // Stamp with the same elapsed-seconds prefix as the relayed cargo output
    // when that prefix is on, so the two read as one stream in a CI log.
    let stamp_from = super::timestamp_tee::should_timestamp(
        crate::core::EnvKey::SoldrTimestampLines
            .var()
            .ok()
            .as_deref(),
        std::io::stderr().is_terminal(),
    )
    .then(Instant::now);
    let sink = CacheLineSink::for_capture(porcelain);
    let deferred = sink.deferred();
    let tail = CacheStateTail::start(
        super::embedded_compile_journal_path(paths),
        journal_start_offset,
        stamp_from,
        BuildScope::resolve(args),
        sink,
    );
    Some(CacheStateTailStart { tail, deferred })
}

/// Tell a tail started by [`start_tail`] that Cargo exited. Returns at once;
/// [`finish_tail`] drains the final records and joins it (soldr#4633).
pub(crate) fn request_tail_stop(tail: Option<&CacheStateTail>) {
    if let Some(tail) = tail {
        tail.request_stop();
    }
}

/// Drain and join a tail once the session is finalized. `expected` is the
/// session's [`expected_records`], or `None` when unknown.
pub(crate) fn finish_tail(tail: Option<CacheStateTail>, expected: Option<u64>) {
    if let Some(tail) = tail {
        tail.finish(expected);
    }
}

/// Read the finished build's session summary, once, for both the tail's final
/// drain ([`finish_tail`]) and the stats line ([`emit_build_stats`]).
///
/// `None` when the run compiled nothing cacheable or had no zccache session.
pub(crate) fn read_session_summary(
    cache_plan: &CargoCachePlan,
    args: &[String],
) -> Option<SessionStatsRead> {
    // soldr#4018: no compile, so any summary on disk is another build's.
    if !super::cargo_args_are_cacheable(args) {
        return None;
    }
    let session = cache_plan.zccache_session()?;
    Some(read_build_cache_summary(
        &session.session_stats_path,
        &session.session_id,
    ))
}

/// The records a tail still owes for `summary` ([`expected_records`]); `None`
/// unless the summary provably belongs to this session.
pub(crate) fn expected_records_for(summary: Option<&SessionStatsRead>) -> Option<u64> {
    match summary {
        Some(SessionStatsRead::Fresh(summary)) => Some(expected_records(summary)),
        Some(SessionStatsRead::Missing | SessionStatsRead::Stale) | None => None,
    }
}

/// Emit the automatic cache-stats summary for a finished build's session.
pub(crate) fn emit_build_stats(summary: Option<&SessionStatsRead>) {
    match summary {
        Some(SessionStatsRead::Fresh(summary)) => emit_cache_stats(Some(summary)),
        // Nothing was ever written for this cache directory: an empty
        // invocation keeps printing nothing.
        Some(SessionStatsRead::Missing) | None => {}
        // soldr#3540: the finalize at the end of this build was a no-op
        // (daemon unreachable), so the file still holds an earlier build's
        // numbers. Say that instead of repeating them as this build's.
        Some(SessionStatsRead::Stale) => emit_stale_stats_notice(),
    }
}

/// Print the soldr#3540 stale-stats notice, unless the surface is disabled.
fn emit_stale_stats_notice() {
    if enabled() {
        eprintln!("{}", stale_stats_message());
    }
}

/// The line printed when the stats file belongs to an earlier session.
///
/// Pure so the stale branch is unit-asserted without capturing stderr.
fn stale_stats_message() -> String {
    "soldr: no stats for this session (cache summary file is from an earlier build)".to_string()
}

/// Print the automatic cache-stats summary to stderr, unless the surface is
/// disabled or nothing cacheable resolved. Called at the build tail beside the
/// log-paths summary.
pub(crate) fn emit_cache_stats(summary: Option<&BuildCacheSummary>) {
    if !enabled() {
        return;
    }
    let Some(summary) = summary else {
        return;
    };
    if let Some(message) = cache_stats_message(summary, crate::color_choice::stderr_enabled()) {
        eprintln!("{message}");
    }
}

/// The hit/miss classification a journal record carries, if it is one we
/// annotate. `error` / `cached_error` records are neither and are skipped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Hit,
    Miss,
    /// A miss zccache refused to cache by design. zccache journals these as
    /// a plain `miss` (zackees/zccache#1865: PGO inputs and other
    /// passthroughs land there), distinguished only by
    /// `miss_reason: "uncacheable_input"` — counting them as `[MISS]` reads
    /// as a failing cache when it is working exactly as intended.
    NotCacheable,
}

impl Outcome {
    /// Classify a journal record. `miss_reason` is read because zccache
    /// emits only `hit`/`miss`/`error`/`cached_error`/`link_hit`/`link_miss`
    /// as outcomes; the reason is what separates a genuine miss from a
    /// deliberate passthrough. Unknown outcome strings stay `None` (never
    /// rendered as a miss).
    fn parse(outcome: &str, miss_reason: Option<&str>) -> Option<Self> {
        match outcome {
            "hit" | "link_hit" => Some(Self::Hit),
            "miss" | "link_miss" => Some(if miss_reason == Some(MISS_REASON_UNCACHEABLE_INPUT) {
                Self::NotCacheable
            } else {
                Self::Miss
            }),
            _ => None,
        }
    }
}

/// zccache's `miss_reason` bucket for an invocation that is intrinsically
/// uncacheable — `compile_journal::miss_reason::UNCACHEABLE_INPUT` upstream.
/// The one label zccache stamps on the passthroughs soldr#3540 was counting
/// as misses; the closed set of reasons lives there, so this mirrors it.
const MISS_REASON_UNCACHEABLE_INPUT: &str = "uncacheable_input";

/// `FLAG X` / `FLAG=X` out of a rustc argv.
fn rustc_arg_value(args: &[serde_json::Value], flag: &str) -> Option<String> {
    let mut iter = args.iter().filter_map(serde_json::Value::as_str);
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().map(str::to_string);
        }
        if let Some(value) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.to_string());
        }
    }
    None
}

/// One hit/miss compile record from the journal. The journal's ephemeral shape
/// omits the derived `crate_name` field, so the name comes from `--crate-name`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct JournalUnit {
    crate_name: String,
    outcome: Outcome,
    /// rustc's `--out-dir`, which lies under the target directory of the build
    /// that ran this compile.
    out_dir: Option<PathBuf>,
}

/// Render one per-unit annotation line for a resolved compile.
fn render_line(crate_name: &str, outcome: Outcome, use_color: bool) -> String {
    let tag = match outcome {
        Outcome::Hit => paint("[HIT!]", GREEN, use_color),
        Outcome::Miss => paint("[MISS]", YELLOW, use_color),
        Outcome::NotCacheable => paint("[NC]", DIM, use_color),
    };
    format!("soldr[cache] {crate_name} {tag}")
}

/// Parse a chunk of compile-journal JSONL into the hit/miss units that carry a
/// derivable crate name.
///
/// Pure over its input so it is unit-tested with no daemon: malformed lines,
/// non-hit/miss outcomes (`error`, `cached_error`, and any outcome string
/// outside zccache's set), and records with no `--crate-name` (version probes
/// and other uncacheable inputs) are all skipped rather than rendered as
/// `? [MISS]`. A `miss` whose `miss_reason` says the input is intrinsically
/// uncacheable renders `[NC]`, not `[MISS]` (soldr#3540).
#[cfg(test)]
fn parse_journal_chunk(chunk: &str) -> Vec<JournalUnit> {
    parse_journal_chunk_counted(chunk).0
}

/// [`parse_journal_chunk`] plus the number of records that carried a hit,
/// miss or passthrough outcome, with or without a crate name: the count the
/// tail compares with the session summary (soldr#4633).
fn parse_journal_chunk_counted(chunk: &str) -> (Vec<JournalUnit>, u64) {
    let mut out = Vec::new();
    let mut resolved = 0;
    for line in chunk.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let outcome = value
            .get("outcome")
            .and_then(serde_json::Value::as_str)
            .and_then(|outcome| {
                Outcome::parse(
                    outcome,
                    value.get("miss_reason").and_then(serde_json::Value::as_str),
                )
            });
        let Some(outcome) = outcome else {
            continue;
        };
        resolved += 1;
        let Some(args) = value.get("args").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let Some(crate_name) = rustc_arg_value(args, "--crate-name") else {
            continue;
        };
        out.push(JournalUnit {
            crate_name,
            outcome,
            out_dir: rustc_arg_value(args, "--out-dir").map(PathBuf::from),
        });
    }
    (out, resolved)
}

/// The target root this build writes into (soldr#3143), from the shared
/// resolver (soldr#3203). Should Cargo still disagree -- a `--config <file>`
/// it does not model, say -- [`ScopedLines`]' fallback keeps every line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BuildScope {
    roots: Vec<PathBuf>,
}

impl BuildScope {
    pub(crate) fn resolve(args: &[String]) -> Self {
        let roots = std::env::current_dir()
            .ok()
            .and_then(|cwd| {
                crate::core::cargo_target_dir::resolve_cargo_target_dir(
                    &crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(&cwd, args),
                )
            })
            .into_iter()
            .collect();
        Self { roots }
    }

    fn contains(&self, out_dir: &Path) -> bool {
        self.roots.iter().any(|root| out_dir.starts_with(root))
    }
}

/// Bound on lines held while the scope is unconfirmed.
const MAX_HELD_LINES: usize = 4096;

/// The per-unit lines of one build, filtered by [`BuildScope`] without ever
/// losing output to a wrong resolution (soldr#3143).
///
/// A unit whose `--out-dir` lies under a scope root is this build's and prints
/// at once. One that does not is *held*, not dropped, until some unit matches:
/// that match proves the scope found this build's real target, and only then
/// are held and later non-matching units discarded as another build's. If
/// nothing ever matches, the scope guessed wrong -- a `target-dir` set
/// somewhere it does not look -- and [`Self::finish`] releases everything held,
/// which is exactly what printed before the filter existed.
struct ScopedLines {
    scope: BuildScope,
    confirmed: bool,
    held: Vec<String>,
}

impl ScopedLines {
    fn new(scope: BuildScope) -> Self {
        Self {
            scope,
            confirmed: false,
            held: Vec::new(),
        }
    }

    /// The line to print now for `unit`, if any.
    fn accept(&mut self, unit: &JournalUnit, use_color: bool) -> Option<String> {
        let line = render_line(&unit.crate_name, unit.outcome, use_color);
        let Some(out_dir) = unit.out_dir.as_deref() else {
            // Cannot be attributed either way: print it, as before.
            return Some(line);
        };
        if self.scope.roots.is_empty() || self.scope.contains(out_dir) {
            if !self.confirmed {
                self.confirmed = true;
                self.held.clear();
            }
            return Some(line);
        }
        if !self.confirmed && self.held.len() < MAX_HELD_LINES {
            self.held.push(line);
        }
        None
    }

    /// Lines still owed once the build ends: the held ones, only if the scope
    /// was never confirmed.
    fn finish(self) -> Vec<String> {
        if self.confirmed {
            Vec::new()
        } else {
            self.held
        }
    }
}

/// What the front door tells a running tail.
enum TailSignal {
    /// Cargo exited: drain what has landed and stop polling at
    /// [`TAIL_POLL`] intervals, but keep waiting for [`TailSignal::Settle`].
    Stop,
    /// The front door finished the session and knows how many compiles it
    /// resolved (`None` when the session summary is unavailable). The tail
    /// drains the records still owed, prints its held lines and exits.
    Settle(Option<u64>),
}

/// A live tail over the compile journal that writes per-unit HIT/MISS lines as
/// records land, for the lifetime of one cargo run.
///
/// The thread writes whole lines through its [`CacheLineSink`]; on the default
/// stderr sink a rare interleave with the relayed cargo stream is cosmetic and
/// does not warrant sharing a lock with the front door's output tee, and on the
/// deferred sink nothing is interleaved at all.
///
/// Stopping is split in two (soldr#4633). [`Self::request_stop`] is called the
/// moment Cargo exits and returns at once; [`Self::finish`] is called once the
/// front door has finalized the session, with the number of compiles the
/// session resolved. The daemon journals records asynchronously, so the last
/// compile's record can land after Cargo exits: the grace that waits for it
/// now overlaps the session teardown instead of running after it, and ends as
/// soon as every expected record has been read -- at once for a no-op build.
pub(crate) struct CacheStateTail {
    signals: mpsc::Sender<TailSignal>,
    handle: Option<JoinHandle<()>>,
}

impl CacheStateTail {
    /// Start tailing `journal_path` from `start_offset`. When `stamp_from` is
    /// `Some`, each line is prefixed with elapsed seconds in the same format as
    /// the relayed cargo output (`should_timestamp`), so the two read as one
    /// stream in a CI log.
    ///
    /// Returns `None` — printing nothing — when the surface is disabled, so the
    /// caller can hold an `Option` without branching.
    pub(crate) fn start(
        journal_path: PathBuf,
        start_offset: u64,
        stamp_from: Option<Instant>,
        scope: BuildScope,
        sink: CacheLineSink,
    ) -> Option<Self> {
        Self::start_with_grace(
            journal_path,
            start_offset,
            stamp_from,
            scope,
            sink,
            FINAL_RECORD_GRACE,
        )
    }

    /// [`Self::start`] with an explicit final-record grace, so tests can make
    /// the grace long enough that only the expected count can end it.
    fn start_with_grace(
        journal_path: PathBuf,
        start_offset: u64,
        stamp_from: Option<Instant>,
        scope: BuildScope,
        sink: CacheLineSink,
        grace: Duration,
    ) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let use_color = crate::color_choice::stderr_enabled();
        let (signals, received) = mpsc::channel();
        let reader = JournalReader {
            journal_path,
            offset: start_offset,
            pending: Vec::new(),
            resolved: 0,
            grace,
            use_color,
            stamp_from,
            lines: ScopedLines::new(scope),
            sink,
        };
        let handle = std::thread::Builder::new()
            .name("soldr-cache-states".into())
            .spawn(move || tail_loop(reader, &received))
            .ok()?;
        Some(Self {
            signals,
            handle: Some(handle),
        })
    }

    /// Cargo has exited: stop polling. Returns without waiting.
    pub(crate) fn request_stop(&self) {
        // A send fails only when the thread already exited, which leaves
        // nothing to stop.
        let _ = self.signals.send(TailSignal::Stop);
    }

    /// Drain the records the session still owes, then join the thread.
    ///
    /// `expected` is the number of hit/miss compiles the session resolved
    /// ([`expected_records`]); `None` waits the full [`FINAL_RECORD_GRACE`].
    pub(crate) fn finish(mut self, expected: Option<u64>) {
        let _ = self.signals.send(TailSignal::Stop);
        let _ = self.signals.send(TailSignal::Settle(expected));
        if let Some(handle) = self.handle.take() {
            if let Err((_, err)) =
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
            {
                eprintln!("soldr: cache state tail join failed: {err}");
            }
        }
    }

    /// Signal the tail to drain any final records and stop, then join it,
    /// without a session count: waits the full grace.
    pub(crate) fn stop_and_join(self) {
        self.finish(None);
    }
}

/// How long after Cargo exits the tail keeps reading for records the daemon
/// has not yet journaled. A ceiling, not a delay: the wait ends as soon as the
/// expected records are in.
const FINAL_RECORD_GRACE: Duration = Duration::from_millis(100);

/// Poll interval while waiting for the last expected records.
const FINAL_RECORD_POLL: Duration = Duration::from_millis(2);

/// The number of journal records a finished session owes the tail, from its
/// build-scoped summary: every compile zccache resolved as a hit, a miss, or a
/// deliberate passthrough. Errors are not annotated, so they are not awaited.
///
/// The summary is a daemon-wide counter diff over the build, exactly like the
/// journal window, so a concurrent build raises both sides alike. If the two
/// ever disagree upwards the tail simply waits the full grace, as it always
/// did.
pub(crate) fn expected_records(summary: &BuildCacheSummary) -> u64 {
    summary.hits + summary.misses + summary.non_cacheable
}

/// The per-run journal cursor the tail thread owns.
struct JournalReader {
    journal_path: PathBuf,
    offset: u64,
    pending: Vec<u8>,
    /// Hit/miss/passthrough records read so far, in any scope (the session
    /// summary they are compared against is daemon-wide too).
    resolved: u64,
    /// Ceiling on the wait for records still owed after Cargo exits.
    grace: Duration,
    use_color: bool,
    stamp_from: Option<Instant>,
    lines: ScopedLines,
    sink: CacheLineSink,
}

impl JournalReader {
    /// Read the journal from `offset` to EOF, emit a line for every *complete*
    /// (newline-terminated) record, and advance `offset`. A trailing partial
    /// line is buffered in `pending` until its newline arrives.
    fn drain(&mut self) {
        let Ok(mut file) = std::fs::File::open(&self.journal_path) else {
            return;
        };
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return;
        };
        if len <= self.offset {
            return;
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        if file.read_to_end(&mut buf).is_err() {
            return;
        }
        // Advance past all bytes read so the next poll does not re-read them.
        self.offset += buf.len() as u64;
        // Accumulate raw bytes and decode only whole lines: a multi-byte UTF-8
        // char (e.g. in a non-ASCII crate path) can straddle a poll boundary,
        // so converting per-read would corrupt it — converting per complete
        // line keeps both halves together.
        self.pending.extend_from_slice(&buf);
        if let Some(last_nl) = self.pending.iter().rposition(|&b| b == b'\n') {
            let complete: Vec<u8> = self.pending.drain(..=last_nl).collect();
            let (units, resolved) =
                parse_journal_chunk_counted(&String::from_utf8_lossy(&complete));
            self.resolved += resolved;
            for unit in units {
                if let Some(line) = self.lines.accept(&unit, self.use_color) {
                    emit(&line, self.stamp_from, &self.sink);
                }
            }
        }
    }

    /// Read until `expected` records have landed or the grace that started
    /// at `stopped_at` runs out, then release any held lines.
    fn settle(mut self, stopped_at: Instant, expected: Option<u64>) {
        let deadline = stopped_at + self.grace;
        loop {
            self.drain();
            if expected.is_some_and(|expected| self.resolved >= expected) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(FINAL_RECORD_POLL));
        }
        for line in self.lines.finish() {
            emit(&line, self.stamp_from, &self.sink);
        }
    }
}

fn tail_loop(mut reader: JournalReader, signals: &mpsc::Receiver<TailSignal>) {
    use crate::platform::wait::{recv_for, WaitError};
    // Live phase: poll until Cargo exits. The receive doubles as the poll
    // sleep, so a stop wakes the thread at once rather than after the rest of
    // a 100 ms interval (soldr#4633).
    let settled = loop {
        reader.drain();
        match recv_for(signals, TAIL_POLL) {
            Ok(TailSignal::Stop) => break None,
            Ok(TailSignal::Settle(expected)) => break Some(expected),
            Err(WaitError::TimedOut(_)) => {}
            // The owner went away without settling: finish with the full grace.
            Err(WaitError::Disconnected) => break Some(None),
        }
    };
    let stopped_at = Instant::now();
    let expected = match settled {
        Some(expected) => expected,
        None => {
            // Read what landed while the front door finalizes the session.
            reader.drain();
            loop {
                match recv_for(signals, crate::platform::wait::HELPER_JOIN) {
                    Ok(TailSignal::Stop) => {}
                    Ok(TailSignal::Settle(expected)) => break expected,
                    Err(_) => break None,
                }
            }
        }
    };
    reader.settle(stopped_at, expected);
}

#[cfg(test)]
#[path = "cache_states_tests.rs"]
mod tests;
