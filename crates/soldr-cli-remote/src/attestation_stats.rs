//! Privacy-preserving statistics for remote build attestations.

use std::io::Write as _;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

pub mod live;
pub mod outbox;
mod server;
pub use server::{run, AttestationCommand};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timing {
    pub version: u8,
    pub started_unix_ms: u64,
    pub lock_ms: u64,
    pub preparation_ms: u64,
    pub command_ms: u64,
    pub postprocessing_ms: u64,
    pub worker_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_ms: Option<u64>,
}

pub struct WorkerTimer {
    started: Instant,
    phase: Instant,
    timing: Timing,
}

impl WorkerTimer {
    pub fn start() -> Self {
        let started = Instant::now();
        Self {
            started,
            phase: started,
            timing: Timing {
                version: 1,
                started_unix_ms: unix_ms(),
                lock_ms: 0,
                preparation_ms: 0,
                command_ms: 0,
                postprocessing_ms: 0,
                worker_ms: 0,
                publication_ms: None,
            },
        }
    }

    fn next_phase(&mut self) -> u64 {
        let now = Instant::now();
        let elapsed = now.duration_since(self.phase).as_millis() as u64;
        self.phase = now;
        elapsed
    }

    pub fn locked(&mut self) -> u64 {
        let ms = self.next_phase();
        self.timing.lock_ms = ms;
        ms
    }

    pub fn command_started(&mut self) -> u64 {
        let ms = self.next_phase();
        self.timing.preparation_ms = ms;
        ms
    }

    pub fn command_finished(&mut self) -> u64 {
        let ms = self.next_phase();
        self.timing.command_ms = ms;
        ms
    }

    pub fn finish(mut self) -> Timing {
        self.timing.postprocessing_ms = self.next_phase();
        self.timing.worker_ms = self.phase.duration_since(self.started).as_millis() as u64;
        self.timing
    }
}

/// Classifies a remote session outcome so infrastructure/worker faults are
/// separated from normal non-zero command exit codes (soldr#4534, soldr#4537,
/// forge-ci/forge-ci.com#66).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Ok,
    CommandFailed,
    WorkerFault,
}

impl OutcomeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::CommandFailed => "command_failed",
            Self::WorkerFault => "worker_fault",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ok" => Some(Self::Ok),
            "command_failed" => Some(Self::CommandFailed),
            "worker_fault" => Some(Self::WorkerFault),
            _ => None,
        }
    }

    /// Classify a completed remote command run.
    ///
    /// * `command_status_code`: `ExitStatus::code()` from the launched command
    ///   (`None` when terminated by a signal such as OOM/SIGKILL/timeout).
    /// * `postprocess_failed`: `true` if worker-side postprocessing
    ///   (`cache_saved == Some(false)` or `cook_ready == Some(false)`) failed.
    /// * `worker_fault_detected`: `true` if output matched a worker
    ///   infrastructure fault marker (e.g. build-lease timeout or missing
    ///   host system dependency).
    pub fn classify_command_run(
        command_status_code: Option<i32>,
        postprocess_failed: bool,
        worker_fault_detected: bool,
    ) -> Self {
        if postprocess_failed || worker_fault_detected {
            return Self::WorkerFault;
        }
        match command_status_code {
            Some(0) => Self::Ok,
            Some(_) => Self::CommandFailed,
            None => Self::WorkerFault,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub version: u8,
    pub worker: String,
    pub session: String,
    pub action: String,
    pub target: Option<String>,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_kind: Option<OutcomeKind>,
    pub timing: Timing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Debug, Serialize)]
struct RecentCompletion {
    worker: String,
    session: String,
    action: String,
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome_kind: Option<OutcomeKind>,
    started_unix_ms: u64,
    finished_unix_ms: u64,
    worker_ms: u64,
    command_ms: u64,
    publication_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    lock_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preparation_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    postprocessing_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct Stats {
    version: u8,
    start_unix_ms: u64,
    end_unix_ms: u64,
    completed: usize,
    succeeded: usize,
    failed: usize,
    command_failures: usize,
    worker_faults: usize,
    worker_ms: Distribution,
    command_ms: Distribution,
    publication_ms: Distribution,
    lock_ms: Distribution,
    preparation_ms: Distribution,
    postprocessing_ms: Distribution,
    recent: Vec<RecentCompletion>,
}

const MAX_RECENT_COMPLETIONS: usize = 25;

#[derive(Debug, Serialize)]
struct Distribution {
    p50: Option<u64>,
    p95: Option<u64>,
}

const DAY_MS: u64 = 86_400_000;
const RETENTION_MS: u64 = 30 * DAY_MS;
const ACK_HEADER: &str = "x-soldr-attestation-ingest";

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn client_receipt(
    session: &str,
    attestation_ms: u64,
    total_ms: u64,
    downloaded: bool,
) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "session": session,
        "attestation_ms": attestation_ms,
        "artifact_download_ms": downloaded.then_some(total_ms - attestation_ms),
        "total_ms": total_ms,
    }))
}

pub fn write_explicit_client_receipt(
    attestation: &Path,
    session: &str,
    started: Instant,
    attestation_ms: u64,
    downloaded: bool,
) {
    if session.len() != 32 || !session.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return;
    }
    let receipt = client_receipt(
        session,
        attestation_ms,
        started.elapsed().as_millis() as u64,
        downloaded,
    );
    let result = receipt.map_err(std::io::Error::other).and_then(|receipt| {
        std::fs::File::create_new(attestation.with_extension(format!("{session}.client-timing")))?
            .write_all(&receipt)
    });
    if let Err(error) = result {
        eprintln!("soldr: could not record Forge CI client timing: {error}");
    }
}

/// Columns added after the original nine-column schema, in migration order.
const ADDED_COLUMNS: [(&str, &str); 7] = [
    ("lock_ms", "INTEGER"),
    ("preparation_ms", "INTEGER"),
    ("postprocessing_ms", "INTEGER"),
    ("repo", "TEXT"),
    ("branch", "TEXT"),
    ("commit_sha", "TEXT"),
    ("outcome_kind", "TEXT"),
];

fn open(path: &Path) -> rusqlite::Result<Connection> {
    crate::cache_lib::sqlite_open::open_wal_with_setup_or_recover(
        path,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |database| {
            // Inspect before writing. DDL takes the write lock even when it
            // changes nothing, so running it on every open made concurrent
            // openers queue behind each other's fsyncs; under I/O pressure that
            // queue outlasted the busy budget (`database is locked`). A database
            // whose schema is already current is now opened with reads only.
            if schema_is_current(database)? {
                return Ok(());
            }
            database.execute_batch(
                "CREATE TABLE IF NOT EXISTS completions (
                     worker TEXT NOT NULL, session TEXT NOT NULL,
                     started_ms INTEGER NOT NULL, exit_code INTEGER NOT NULL,
                     action TEXT NOT NULL, target TEXT,
                     worker_ms INTEGER NOT NULL, command_ms INTEGER NOT NULL,
                     publication_ms INTEGER NOT NULL,
                     lock_ms INTEGER, preparation_ms INTEGER, postprocessing_ms INTEGER,
                     repo TEXT, branch TEXT, commit_sha TEXT, outcome_kind TEXT,
                     PRIMARY KEY(worker, session)
                 );
                 CREATE INDEX IF NOT EXISTS completions_started ON completions(started_ms);",
            )?;
            let existing = table_columns(database)?;
            for (column, ty) in ADDED_COLUMNS {
                if existing.contains(column) {
                    continue;
                }
                let sql = format!("ALTER TABLE completions ADD COLUMN {column} {ty}");
                if let Err(error) = database.execute(&sql, []) {
                    // A concurrent opener may have added it since we looked.
                    if !error.to_string().contains("duplicate column name") {
                        return Err(error);
                    }
                }
            }
            Ok(())
        },
    )
}

fn table_columns(database: &Connection) -> rusqlite::Result<std::collections::HashSet<String>> {
    let mut statement = database.prepare("PRAGMA table_info(completions)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(columns)
}

/// True when the table, every added column and the index already exist.
fn schema_is_current(database: &Connection) -> rusqlite::Result<bool> {
    let columns = table_columns(database)?;
    if columns.is_empty()
        || !ADDED_COLUMNS
            .iter()
            .all(|(column, _)| columns.contains(*column))
    {
        return Ok(false);
    }
    database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type = 'index' AND name = 'completions_started')",
        [],
        |row| row.get(0),
    )
}

fn prune(database: &Connection, now: u64) -> rusqlite::Result<()> {
    database.execute(
        "DELETE FROM completions WHERE started_ms < ?1",
        [now.saturating_sub(RETENTION_MS)],
    )?;
    Ok(())
}

fn insert(database: &Connection, event: &Completion, now: u64) -> rusqlite::Result<bool> {
    let inserted = crate::cache_lib::sqlite_open::retry_write_txn(
        database,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |transaction| {
            prune(transaction, now)?;
            transaction.execute(
                "INSERT INTO completions (
                     worker, session, started_ms, exit_code, action, target,
                     worker_ms, command_ms, publication_ms,
                     lock_ms, preparation_ms, postprocessing_ms,
                     repo, branch, commit_sha, outcome_kind
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                 ON CONFLICT(worker, session) DO NOTHING",
                params![
                    event.worker,
                    event.session,
                    event.timing.started_unix_ms,
                    event.exit_code,
                    event.action,
                    event.target,
                    event.timing.worker_ms,
                    event.timing.command_ms,
                    event.timing.publication_ms.unwrap_or_default(),
                    event.timing.lock_ms,
                    event.timing.preparation_ms,
                    event.timing.postprocessing_ms,
                    event.repo,
                    event.branch,
                    event.commit,
                    event.outcome_kind.map(OutcomeKind::as_str),
                ],
            )
        },
    )?;
    Ok(inserted == 1)
}

fn distribution(mut samples: Vec<u64>) -> Distribution {
    samples.sort_unstable();
    let percentile = |percent: usize| {
        let rank = (samples.len() * percent).div_ceil(100);
        rank.checked_sub(1).map(|index| samples[index])
    };
    Distribution {
        p50: percentile(50),
        p95: percentile(95),
    }
}

fn query(database: &Connection, start: u64, end: u64) -> rusqlite::Result<Stats> {
    let mut statement = database.prepare(
        "SELECT worker, session, started_ms, exit_code, action, target,
                worker_ms, command_ms, publication_ms,
                lock_ms, preparation_ms, postprocessing_ms,
                repo, branch, commit_sha, outcome_kind
         FROM completions
         WHERE started_ms >= ?1 AND started_ms < ?2
         ORDER BY started_ms DESC",
    )?;
    let mut rows = statement.query([start, end])?;
    let mut succeeded = 0;
    let mut command_failures = 0;
    let mut worker_faults = 0;
    let mut worker_ms = Vec::new();
    let mut command_ms = Vec::new();
    let mut publication_ms = Vec::new();
    let mut lock_ms = Vec::new();
    let mut preparation_ms = Vec::new();
    let mut postprocessing_ms = Vec::new();
    let mut recent = Vec::new();
    while let Some(row) = rows.next()? {
        let started_unix_ms: u64 = row.get(2)?;
        let exit_code: i32 = row.get(3)?;
        let w_ms: u64 = row.get(6)?;
        let c_ms: u64 = row.get(7)?;
        let p_ms: u64 = row.get(8)?;
        let l_ms: Option<u64> = row.get(9)?;
        let pr_ms: Option<u64> = row.get(10)?;
        let po_ms: Option<u64> = row.get(11)?;
        let outcome_raw: Option<String> = row.get(15)?;
        let outcome_kind = outcome_raw.as_deref().and_then(OutcomeKind::parse);
        let effective_ok = outcome_kind.map_or(exit_code == 0, |kind| kind == OutcomeKind::Ok);
        succeeded += usize::from(effective_ok);
        command_failures += usize::from(outcome_kind == Some(OutcomeKind::CommandFailed));
        worker_faults += usize::from(outcome_kind == Some(OutcomeKind::WorkerFault));
        worker_ms.push(w_ms);
        command_ms.push(c_ms);
        publication_ms.push(p_ms);
        if let Some(value) = l_ms {
            lock_ms.push(value);
        }
        if let Some(value) = pr_ms {
            preparation_ms.push(value);
        }
        if let Some(value) = po_ms {
            postprocessing_ms.push(value);
        }
        if recent.len() < MAX_RECENT_COMPLETIONS {
            recent.push(RecentCompletion {
                worker: row.get(0)?,
                session: row.get(1)?,
                started_unix_ms,
                finished_unix_ms: started_unix_ms.saturating_add(w_ms).saturating_add(p_ms),
                exit_code,
                outcome_kind,
                action: row.get(4)?,
                target: row.get(5)?,
                repo: row.get(12)?,
                branch: row.get(13)?,
                commit: row.get(14)?,
                worker_ms: w_ms,
                command_ms: c_ms,
                publication_ms: p_ms,
                lock_ms: l_ms,
                preparation_ms: pr_ms,
                postprocessing_ms: po_ms,
            });
        }
    }
    Ok(Stats {
        version: 1,
        start_unix_ms: start,
        end_unix_ms: end,
        completed: worker_ms.len(),
        succeeded,
        failed: worker_ms.len() - succeeded,
        command_failures,
        worker_faults,
        worker_ms: distribution(worker_ms),
        command_ms: distribution(command_ms),
        publication_ms: distribution(publication_ms),
        lock_ms: distribution(lock_ms),
        preparation_ms: distribution(preparation_ms),
        postprocessing_ms: distribution(postprocessing_ms),
        recent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_survive_restart_and_count_each_completed_session_once() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = scratch.path().join("stats.sqlite");
        let database = open(&path).unwrap();
        let now = unix_ms();
        let start = now - 20;
        let mut event = Completion {
            version: 1,
            worker: "e640".into(),
            session: "1".repeat(32),
            action: "build".into(),
            target: Some("x86_64-unknown-linux-gnu".into()),
            exit_code: 0,
            outcome_kind: Some(OutcomeKind::Ok),
            repo: Some("forge-ci/soldr".into()),
            branch: Some("main".into()),
            commit: Some("a".repeat(40)),
            timing: Timing {
                version: 1,
                started_unix_ms: start,
                lock_ms: 0,
                preparation_ms: 1,
                command_ms: 8,
                postprocessing_ms: 1,
                worker_ms: 10,
                publication_ms: Some(2),
            },
        };
        assert!(insert(&database, &event, now).unwrap());
        assert!(!insert(&database, &event, now).unwrap());
        event.session = "2".repeat(32);
        event.exit_code = 1;
        event.outcome_kind = Some(OutcomeKind::CommandFailed);
        event.timing.started_unix_ms += 1;
        event.timing.command_ms = 18;
        event.timing.worker_ms = 20;
        assert!(insert(&database, &event, now).unwrap());
        drop(database);

        let database = open(&path).unwrap();
        let stats = query(&database, start, now).unwrap();
        assert_eq!((stats.completed, stats.succeeded, stats.failed), (2, 1, 1));
        assert_eq!((stats.command_failures, stats.worker_faults), (1, 0));
        assert_eq!(
            (stats.worker_ms.p50, stats.worker_ms.p95),
            (Some(10), Some(20))
        );
        assert_eq!(stats.command_ms.p95, Some(18));
        assert_eq!(query(&database, start, start + 1).unwrap().completed, 1);
        assert_eq!(query(&database, now, now + 1).unwrap().worker_ms.p95, None);
        let expired = now - RETENTION_MS - 1;
        event.session = "3".repeat(32);
        event.timing.started_unix_ms = expired;
        assert!(insert(&database, &event, expired).unwrap());
        prune(&database, now).unwrap();
        assert_eq!(query(&database, expired, expired + 1).unwrap().completed, 0);
    }

    #[test]
    fn open_migrates_legacy_nine_column_database_and_exposes_stage_timings_and_recent() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = scratch.path().join("legacy.sqlite");
        let now = unix_ms();
        {
            let legacy = crate::cache_lib::sqlite_open::open_read_write(
                &path,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            )
            .unwrap();
            legacy
                .execute_batch(
                    "CREATE TABLE completions (
                         worker TEXT NOT NULL, session TEXT NOT NULL,
                         started_ms INTEGER NOT NULL, exit_code INTEGER NOT NULL,
                         action TEXT NOT NULL, target TEXT,
                         worker_ms INTEGER NOT NULL, command_ms INTEGER NOT NULL,
                         publication_ms INTEGER NOT NULL,
                         PRIMARY KEY(worker, session)
                     );",
                )
                .unwrap();
            legacy
                .execute(
                    "INSERT INTO completions VALUES (?1, ?2, ?3, 0, 'cargo-check', NULL, 100, 80, 5)",
                    params!["dell-jw22zc3", "a".repeat(32), now - 50],
                )
                .unwrap();
        }
        let database = open(&path).unwrap();
        let fresh = Completion {
            version: 1,
            worker: "dell-fsx3mn2".into(),
            session: "b".repeat(32),
            action: "cargo-clippy".into(),
            target: Some("x86_64-unknown-linux-gnu".into()),
            exit_code: 0,
            outcome_kind: Some(OutcomeKind::Ok),
            repo: Some("forge-ci/soldr".into()),
            branch: Some("main".into()),
            commit: Some("a".repeat(40)),
            timing: Timing {
                version: 1,
                started_unix_ms: now - 10,
                lock_ms: 4,
                preparation_ms: 11,
                command_ms: 200,
                postprocessing_ms: 7,
                worker_ms: 222,
                publication_ms: Some(9),
            },
        };
        assert!(insert(&database, &fresh, now).unwrap());
        let stats = query(&database, now - 100, now).unwrap();
        assert_eq!(stats.completed, 2);
        assert_eq!(stats.lock_ms.p50, Some(4));
        assert_eq!(stats.preparation_ms.p50, Some(11));
        assert_eq!(stats.postprocessing_ms.p50, Some(7));
        assert_eq!(stats.recent.len(), 2);
        assert_eq!(stats.recent[0].session, "b".repeat(32));
        assert_eq!(stats.recent[0].lock_ms, Some(4));
        assert_eq!(stats.recent[0].outcome_kind, Some(OutcomeKind::Ok));
        assert_eq!(stats.recent[1].session, "a".repeat(32));
        assert_eq!(stats.recent[1].lock_ms, None);
        assert_eq!(stats.recent[1].outcome_kind, None);
    }

    #[test]
    fn outcome_kind_classifies_ok_command_failed_and_worker_fault() {
        assert_eq!(
            OutcomeKind::classify_command_run(Some(0), false, false),
            OutcomeKind::Ok
        );
        assert_eq!(
            OutcomeKind::classify_command_run(Some(1), false, false),
            OutcomeKind::CommandFailed
        );
        assert_eq!(
            OutcomeKind::classify_command_run(Some(101), false, false),
            OutcomeKind::CommandFailed
        );
        // Postprocessing failure (cache_saved/cook_ready false) is a worker fault even when command exited 0.
        assert_eq!(
            OutcomeKind::classify_command_run(Some(0), true, false),
            OutcomeKind::WorkerFault
        );
        // Known worker fault marker in output (e.g. missing host dependency or lease timeout).
        assert_eq!(
            OutcomeKind::classify_command_run(Some(101), false, true),
            OutcomeKind::WorkerFault
        );
        // Killed by signal / timeout / OOM (no normal exit code).
        assert_eq!(
            OutcomeKind::classify_command_run(None, false, false),
            OutcomeKind::WorkerFault
        );
    }

    #[test]
    fn outcome_kind_serializes_and_aggregates_with_backward_compatibility() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = scratch.path().join("outcomes.sqlite");
        let database = open(&path).unwrap();
        let now = unix_ms();

        let make =
            |session: char, exit_code: i32, outcome_kind: Option<OutcomeKind>, offset: u64| {
                Completion {
                    version: 1,
                    worker: "dell-fsx3mn2".into(),
                    session: session.to_string().repeat(32),
                    action: "lint".into(),
                    target: Some("x86_64-unknown-linux-gnu".into()),
                    exit_code,
                    outcome_kind,
                    repo: Some("forge-ci/soldr".into()),
                    branch: Some("main".into()),
                    commit: Some("f".repeat(40)),
                    timing: Timing {
                        version: 1,
                        started_unix_ms: now - offset,
                        lock_ms: 1,
                        preparation_ms: 2,
                        command_ms: 10,
                        postprocessing_ms: 1,
                        worker_ms: 14,
                        publication_ms: Some(2),
                    },
                }
            };

        let ok = make('1', 0, Some(OutcomeKind::Ok), 30);
        let cmd_fail = make('2', 101, Some(OutcomeKind::CommandFailed), 20);
        let worker_fault = make('3', 1, Some(OutcomeKind::WorkerFault), 10);

        for (event, expected_wire, expected_exit) in [
            (&ok, "ok", 0),
            (&cmd_fail, "command_failed", 101),
            (&worker_fault, "worker_fault", 1),
        ] {
            let value = serde_json::to_value(event).unwrap();
            assert_eq!(value["exit_code"], expected_exit);
            assert_eq!(value["outcome_kind"], expected_wire);
            let roundtrip: Completion = serde_json::from_value(value).unwrap();
            assert_eq!(roundtrip.exit_code, expected_exit);
            assert_eq!(roundtrip.outcome_kind, event.outcome_kind);
            assert!(insert(&database, event, now).unwrap());
        }

        // Legacy payload omitting `outcome_kind` must still deserialize cleanly.
        let mut legacy_json = serde_json::to_value(&ok).unwrap();
        legacy_json.as_object_mut().unwrap().remove("outcome_kind");
        let legacy: Completion = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(legacy.exit_code, 0);
        assert_eq!(legacy.outcome_kind, None);

        let stats = query(&database, now - 100, now).unwrap();
        let json = serde_json::to_value(&stats).unwrap();
        assert_eq!(json["completed"], 3);
        assert_eq!(json["succeeded"], 1);
        assert_eq!(json["failed"], 2);
        assert_eq!(json["command_failures"], 1);
        assert_eq!(json["worker_faults"], 1);
        assert_eq!(json["recent"][0]["outcome_kind"], "worker_fault");
        assert_eq!(json["recent"][1]["outcome_kind"], "command_failed");
        assert_eq!(json["recent"][2]["outcome_kind"], "ok");
    }

    #[test]
    fn concurrent_cold_opens_on_fresh_stats_db_never_fail_with_sqlite_busy() {
        use std::sync::Arc;

        const ROUNDS: usize = 6;
        const THREADS: usize = 10;

        for round in 0..ROUNDS {
            let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let path = scratch.path().join("completions.sqlite3");
            let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for thread_idx in 0..THREADS {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier
                        .wait_for(crate::platform::wait::HELPER_JOIN)
                        .expect("barrier wait");
                    open(&path).map_err(|error| (round, thread_idx, error))
                }));
            }
            for handle in handles {
                if let Err((round, thread_idx, error)) =
                    crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                        .expect("opener thread must join within budget")
                {
                    panic!(
                        "concurrent attestation_stats::open failed \
                         (round {round}, thread {thread_idx}): {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn attestation_stats_recovers_from_corrupt_sqlite_file() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let path = scratch.path().join("completions.sqlite3");
        std::fs::write(&path, b"corrupt-completions-db").expect("write garbage");

        let conn = open(&path).expect("recover corrupt stats db");
        assert!(
            schema_is_current(&conn).expect("schema check"),
            "recovered stats db must initialize schema"
        );
        assert!(scratch.path().join("completions.sqlite3.corrupt").exists());
    }
}
