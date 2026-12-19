//! Machine-local fenced lease used only by front-door broker resurrection.
//!
//! The database is disposable coordination state, never route state. One
//! acquisition, and then the lease it produces, reuses a single SQLite
//! connection across busy retries and renewals (soldr#5150). Corruption
//! recovery deletes and recreates the file, so before each reuse the
//! connection's file identity is compared with the path's and a replaced file
//! is reopened. Callers close the connection before spawning a child
//! ([`BrokerLease::close_connection`]), so a broker child never inherits a
//! database handle across `spawn()`.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LEASE_DURATION: Duration = Duration::from_secs(5);
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(10);
const ACQUIRE_BUSY_CEILING: Duration = Duration::from_secs(5);
const JITTER_MIN_MS: u64 = 5;
const JITTER_MAX_MS: u64 = 50;

/// The lease database connection one owner reuses across loop iterations
/// (soldr#5150). Opened lazily, so constructing it does no I/O.
#[derive(Debug)]
pub(crate) struct LeaseDatabase {
    path: PathBuf,
    open: Option<OpenLeaseDatabase>,
    opens: u32,
}

#[derive(Debug)]
struct OpenLeaseDatabase {
    connection: Connection,
    identity: Option<LeaseFileIdentity>,
}

/// Device/inode (Unix) or volume/file index (Windows) of the lease file. The
/// length and timestamps change on every write, so they are not part of it.
type LeaseFileIdentity = (Option<u64>, Option<u64>, Option<u64>, Option<u64>);

fn lease_file_identity(path: &Path) -> Option<LeaseFileIdentity> {
    let identity = crate::platform::fs::identity::file_identity(path)?;
    let key = (
        identity.dev,
        identity.ino,
        identity.volume_serial_number,
        identity.file_index,
    );
    (key != (None, None, None, None)).then_some(key)
}

impl LeaseDatabase {
    pub(crate) fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            open: None,
            opens: 0,
        }
    }

    /// The reused connection, opened on first use and reopened when the file
    /// at `path` is no longer the one it was opened on (another contender's
    /// corruption recovery replaced it) or its identity cannot be read.
    fn connection(&mut self, busy_timeout: Duration) -> rusqlite::Result<&mut Connection> {
        let current = lease_file_identity(&self.path);
        let open = match self.open.take() {
            Some(open) if current.is_some() && open.identity == current => open,
            _ => {
                let connection = open_database_with_timeout(&self.path, busy_timeout)?;
                self.opens = self.opens.saturating_add(1);
                OpenLeaseDatabase {
                    connection,
                    identity: lease_file_identity(&self.path),
                }
            }
        };
        let open = self.open.insert(open);
        open.connection.busy_timeout(busy_timeout)?;
        Ok(&mut open.connection)
    }

    /// Close the connection; the next use reopens it.
    fn close(&mut self) {
        self.open = None;
    }
}

/// Fencing identity returned to the one front door authorized to resurrect.
#[derive(Debug)]
pub(crate) struct BrokerLease {
    path: PathBuf,
    database: RefCell<LeaseDatabase>,
    pub(crate) generation: u64,
    pub(crate) nonce: [u8; 16],
    owner_pid: u32,
    owner_start_token: u64,
    boot_id: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BrokerLeaseError {
    #[error(
        "broker resurrection lease database {path:?} remained busy for {waited:?}; last-known holder: {last_known_holder}"
    )]
    Busy {
        path: PathBuf,
        waited: Duration,
        last_known_holder: String,
    },
    #[error("broker resurrection lease was fenced by a newer owner")]
    Fenced,
    #[error("broker resurrection lease database {path:?} failed: {source}")]
    Database {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("broker resurrection lease recovery at {path:?} failed: {source}")]
    Recovery {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("broker image publication failed: {0}")]
    ImagePublication(#[source] std::io::Error),
    #[error("broker resurrection nonce generation failed: {0}")]
    Random(kernal_api::random::RandomError),
}

impl BrokerLease {
    /// Compete for the one-row lease. A dead/reused owner is reclaimed
    /// immediately; expiry authorizes takeover even when the former owner is
    /// still live or SIGSTOP'd.
    pub(crate) fn acquire(path: &Path) -> Result<Self, BrokerLeaseError> {
        Self::acquire_in(&mut LeaseDatabase::new(path))
    }

    /// [`Self::acquire`] through a connection the caller reuses across
    /// attempts (soldr#5150). On success the lease takes the connection over.
    pub(crate) fn acquire_in(database: &mut LeaseDatabase) -> Result<Self, BrokerLeaseError> {
        Self::acquire_with_ceiling_in(database, ACQUIRE_BUSY_CEILING)
    }

    #[cfg(test)]
    fn acquire_with_ceiling(path: &Path, busy_ceiling: Duration) -> Result<Self, BrokerLeaseError> {
        Self::acquire_with_ceiling_in(&mut LeaseDatabase::new(path), busy_ceiling)
    }

    fn acquire_with_ceiling_in(
        database: &mut LeaseDatabase,
        busy_ceiling: Duration,
    ) -> Result<Self, BrokerLeaseError> {
        let path = database.path.clone();
        let path = path.as_path();
        let started = Instant::now();
        let deadline = started + busy_ceiling;
        let owner_pid = std::process::id();
        let owner_start_token = current_process_start_token();
        let boot_id = running_process::broker::host_identity::current().boot_id;
        let mut nonce = [0_u8; 16];
        // No `?` in this function: the Dylint `ban_sqlite_open_in_loop` reads
        // its desugared `FromResidual::from_residual` as an opener because the
        // `Ok` type owns a connection, which would mark every caller as
        // opening per call.
        if let Err(error) = kernal_api::random::SecureRandom::fill(&mut nonce) {
            return Err(BrokerLeaseError::Random(error));
        }
        let mut recovered_corruption = false;
        let mut last_known_holder = None;
        // The ceiling bounds *retrying*, not whether we try at all. Everything
        // above -- the start token, host identity, the nonce -- runs inside the
        // deadline, so a short ceiling on a slow host could be spent before a
        // single acquisition was attempted. The caller then got `Busy` saying
        // the database "never became readable" about a database nobody had
        // opened: a diagnosis of the wrong thing entirely.
        //
        // That is how windows-gnu failed this contract's own test with the
        // `Recovery` it should have reported replaced by that `Busy`.
        let mut attempted = false;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() && attempted {
                return Err(BrokerLeaseError::Busy {
                    path: path.to_path_buf(),
                    waited: busy_ceiling,
                    last_known_holder: last_known_holder
                        .unwrap_or_else(|| "unavailable (database never became readable)".into()),
                });
            }
            attempted = true;
            // A zero `remaining` here means the ceiling is already spent, so
            // this attempt does not block -- it is one non-waiting probe, which
            // is what lets the real error (corruption, fencing) surface instead
            // of a timeout that describes nothing.
            match acquire_once(
                database,
                owner_pid,
                owner_start_token,
                &boot_id,
                nonce,
                remaining.min(SQLITE_BUSY_TIMEOUT),
            ) {
                Ok(Some(generation)) => {
                    return Ok(Self {
                        path: path.to_path_buf(),
                        // Hand the connection over, leaving the caller's
                        // owner closed.
                        database: RefCell::new(LeaseDatabase {
                            path: path.to_path_buf(),
                            open: database.open.take(),
                            opens: std::mem::take(&mut database.opens),
                        }),
                        generation,
                        nonce,
                        owner_pid,
                        owner_start_token,
                        boot_id,
                    });
                }
                Ok(None) => return Err(BrokerLeaseError::Fenced),
                Err(source)
                    if crate::cache_lib::state_store::is_busy(&source)
                        && Instant::now() < deadline =>
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        last_known_holder =
                            read_holder_summary_in(database, remaining.min(SQLITE_BUSY_TIMEOUT))
                                .or(last_known_holder);
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        std::thread::sleep(full_jitter().min(remaining));
                    }
                }
                Err(source) if crate::cache_lib::state_store::is_busy(&source) => {
                    return Err(BrokerLeaseError::Busy {
                        path: path.to_path_buf(),
                        waited: busy_ceiling,
                        last_known_holder: last_known_holder.unwrap_or_else(|| {
                            "unavailable (database never became readable)".into()
                        }),
                    });
                }
                Err(_source) if !recovered_corruption => {
                    if let Err(source) = recover_corrupt_database(database, deadline) {
                        return Err(BrokerLeaseError::Recovery {
                            path: path.to_path_buf(),
                            source,
                        });
                    }
                    recovered_corruption = true;
                }
                Err(source) => {
                    return Err(BrokerLeaseError::Database {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            }
        }
    }

    pub(crate) fn contention_delay() -> Duration {
        full_jitter()
    }

    /// Extend this exact fenced generation on the lease's reused connection.
    pub(crate) fn renew(&self) -> Result<(), BrokerLeaseError> {
        self.retry_on_busy(|| {
            let mut database = self.database.borrow_mut();
            let connection = database
                .connection(SQLITE_BUSY_TIMEOUT)
                .map_err(|source| self.database_error(source))?;
            self.renew_on(connection)
        })
    }

    /// Close the reused connection so no database handle survives into a
    /// child spawned next. The next lease operation reopens it.
    pub(crate) fn close_connection(&self) {
        self.database.borrow_mut().close();
    }

    #[cfg(test)]
    fn connection_opens(&self) -> u32 {
        self.database.borrow().opens
    }

    /// Publish a prepared image while the renewed lease fences takeovers
    /// without holding a SQLite write transaction open across filesystem I/O
    /// (soldr#5082). A slow copy or sync runs before this. No database handle
    /// survives into the broker child.
    pub(crate) fn publish_image(
        &self,
        publish: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<(), BrokerLeaseError> {
        let deadline = Instant::now() + ACQUIRE_BUSY_CEILING;
        let publish_lock_path = self.path.with_file_name("broker-lease-publish.lock");
        let _publish_guard = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&publish_lock_path)
            .map_err(BrokerLeaseError::ImagePublication)
            .and_then(|file| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                kernal_api::platform::fs::lock_exclusive_owned_for(
                    file,
                    remaining.max(Duration::from_millis(50)),
                )
                .map_err(BrokerLeaseError::ImagePublication)
            })?;
        // Short BEGIN IMMEDIATE renew verifies our generation/nonce and
        // extends `expires_ms` to fence competing `BrokerLease::acquire` calls,
        // then closes the SQLite connection BEFORE executing `publish()`.
        let mut connection = self.retry_sqlite_until(deadline, || open_database(&self.path))?;
        let transaction = loop {
            match connection.transaction_with_behavior(TransactionBehavior::Immediate) {
                Ok(transaction) => break transaction,
                Err(source)
                    if crate::cache_lib::state_store::is_busy(&source)
                        && Instant::now() < deadline =>
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        std::thread::sleep(full_jitter().min(remaining));
                    }
                }
                Err(source) => return Err(self.database_error(source)),
            }
        };
        self.renew_on(&transaction)?;
        transaction
            .commit()
            .map_err(|source| self.database_error(source))?;
        drop(connection);
        publish().map_err(BrokerLeaseError::ImagePublication)
    }

    fn retry_on_busy<T>(
        &self,
        mut op: impl FnMut() -> Result<T, BrokerLeaseError>,
    ) -> Result<T, BrokerLeaseError> {
        let deadline = Instant::now() + ACQUIRE_BUSY_CEILING;
        loop {
            match op() {
                Err(BrokerLeaseError::Database { source, .. })
                    if crate::cache_lib::state_store::is_busy(&source)
                        && Instant::now() < deadline =>
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        std::thread::sleep(full_jitter().min(remaining));
                    }
                }
                other => return other,
            }
        }
    }

    fn retry_sqlite_until<T>(
        &self,
        deadline: Instant,
        mut op: impl FnMut() -> Result<T, rusqlite::Error>,
    ) -> Result<T, BrokerLeaseError> {
        loop {
            match op() {
                Ok(value) => return Ok(value),
                Err(source)
                    if crate::cache_lib::state_store::is_busy(&source)
                        && Instant::now() < deadline =>
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        std::thread::sleep(full_jitter().min(remaining));
                    }
                }
                Err(source) => return Err(self.database_error(source)),
            }
        }
    }

    fn renew_on(&self, connection: &Connection) -> Result<(), BrokerLeaseError> {
        let now = unix_now_ms();
        let changed = connection
            .execute(
                "UPDATE broker_lease SET renewed_ms=?1, expires_ms=?2 \
                 WHERE singleton=1 AND generation=?3 AND nonce=?4 \
                 AND owner_pid=?5 AND owner_start_token=?6 AND boot_id=?7",
                params![
                    now,
                    now.saturating_add(LEASE_DURATION.as_millis() as u64),
                    self.generation,
                    &self.nonce[..],
                    self.owner_pid,
                    self.owner_start_token,
                    self.boot_id,
                ],
            )
            .map_err(|source| self.database_error(source))?;
        if changed == 1 {
            Ok(())
        } else {
            Err(BrokerLeaseError::Fenced)
        }
    }

    /// Re-read the row immediately before a mutation or process spawn.
    pub(crate) fn check_fence(&self) -> Result<(), BrokerLeaseError> {
        self.retry_on_busy(|| {
            let mut database = self.database.borrow_mut();
            let connection = database
                .connection(SQLITE_BUSY_TIMEOUT)
                .map_err(|source| self.database_error(source))?;
            let matches = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM broker_lease WHERE singleton=1 \
                     AND generation=?1 AND nonce=?2 AND owner_pid=?3 \
                     AND owner_start_token=?4 AND boot_id=?5 AND expires_ms>?6)",
                    params![
                        self.generation,
                        &self.nonce[..],
                        self.owner_pid,
                        self.owner_start_token,
                        self.boot_id,
                        unix_now_ms(),
                    ],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|source| self.database_error(source))?;
            if matches {
                Ok(())
            } else {
                Err(BrokerLeaseError::Fenced)
            }
        })
    }

    /// Relinquish this exact generation. A newer generation is untouched.
    pub(crate) fn release(&self) {
        let mut database = self.database.borrow_mut();
        let Ok(connection) = database.connection(SQLITE_BUSY_TIMEOUT) else {
            return;
        };
        let _ = connection.execute(
            "UPDATE broker_lease SET expires_ms=0 WHERE singleton=1 \
             AND generation=?1 AND nonce=?2",
            params![self.generation, &self.nonce[..]],
        );
    }

    fn database_error(&self, source: rusqlite::Error) -> BrokerLeaseError {
        BrokerLeaseError::Database {
            path: self.path.clone(),
            source,
        }
    }
}

fn acquire_once(
    database: &mut LeaseDatabase,
    owner_pid: u32,
    owner_start_token: u64,
    boot_id: &str,
    nonce: [u8; 16],
    busy_timeout: Duration,
) -> rusqlite::Result<Option<u64>> {
    let connection = database.connection(busy_timeout)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = unix_now_ms();
    let row = transaction
        .query_row(
            "SELECT generation, owner_pid, owner_start_token, boot_id, expires_ms \
             FROM broker_lease WHERE singleton=1",
            [],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, u64>(4)?,
                ))
            },
        )
        .optional()?;

    let generation = match row {
        None => 1,
        Some((generation, row_owner_pid, row_owner_start_token, row_boot_id, expires_ms))
            if row_boot_id != boot_id
                || !process_matches(row_owner_pid, row_owner_start_token)
                || expires_ms <= now =>
        {
            generation.saturating_add(1)
        }
        Some(_) => return Ok(None),
    };
    transaction.execute(
        "INSERT INTO broker_lease(singleton, generation, nonce, owner_pid, \
         owner_start_token, boot_id, acquired_ms, renewed_ms, expires_ms, \
         attempt, retry_after_ms) VALUES(1, ?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, 1, 0) \
         ON CONFLICT(singleton) DO UPDATE SET generation=excluded.generation, \
         nonce=excluded.nonce, owner_pid=excluded.owner_pid, \
         owner_start_token=excluded.owner_start_token, boot_id=excluded.boot_id, \
         acquired_ms=excluded.acquired_ms, renewed_ms=excluded.renewed_ms, \
         expires_ms=excluded.expires_ms, attempt=broker_lease.attempt+1, retry_after_ms=0",
        params![
            generation,
            &nonce[..],
            owner_pid,
            owner_start_token,
            boot_id,
            now,
            now.saturating_add(LEASE_DURATION.as_millis() as u64),
        ],
    )?;
    transaction.commit()?;
    Ok(Some(generation))
}

fn open_database(path: &Path) -> rusqlite::Result<Connection> {
    open_database_with_timeout(path, SQLITE_BUSY_TIMEOUT)
}

fn open_database_with_timeout(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    let connection = crate::cache_lib::sqlite_open::open_read_write(path, busy_timeout)?;
    // Owner-only lease file. Windows ignores mode bits, so the facade
    // applies them only where they carry meaning.
    crate::platform::fs::permissions::restore_mode(path, Some(0o600)).map_err(|error| {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PERM),
            Some(error.to_string()),
        )
    })?;
    crate::cache_lib::sqlite_open::retry_on_busy(busy_timeout, || {
        connection.pragma_update(None, "synchronous", "OFF")?;
        // Read-only fast path (soldr#5082): if already in WAL mode and the
        // exact schema columns resolve cleanly, skip DDL write locks.
        let mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let schema_ok = connection
            .query_row(
                "SELECT singleton, generation, nonce, owner_pid, owner_start_token, \
                 boot_id, acquired_ms, renewed_ms, expires_ms, attempt, retry_after_ms \
                 FROM broker_lease LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()
            .is_ok();
        if mode.eq_ignore_ascii_case("wal") && schema_ok {
            return Ok(());
        }
        if !mode.eq_ignore_ascii_case("wal") {
            let _switched: String =
                connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS broker_lease (
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                generation INTEGER NOT NULL,
                nonce BLOB NOT NULL,
                owner_pid INTEGER NOT NULL,
                owner_start_token INTEGER NOT NULL,
                boot_id TEXT NOT NULL,
                acquired_ms INTEGER NOT NULL,
                renewed_ms INTEGER NOT NULL,
                expires_ms INTEGER NOT NULL,
                attempt INTEGER NOT NULL,
                retry_after_ms INTEGER NOT NULL
            );",
        )?;
        // CREATE TABLE IF NOT EXISTS deliberately leaves an incompatible table
        // untouched. Preparing this read turns schema drift into a recoverable
        // open failure before a contender mutates the disposable database.
        connection
            .query_row(
                "SELECT singleton, generation, nonce, owner_pid, owner_start_token, \
                 boot_id, acquired_ms, renewed_ms, expires_ms, attempt, retry_after_ms \
                 FROM broker_lease LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()?;
        Ok(())
    })?;
    Ok(connection)
}

#[cfg(test)]
fn read_holder_summary(path: &Path) -> Option<String> {
    read_holder_summary_in(&mut LeaseDatabase::new(path), SQLITE_BUSY_TIMEOUT)
}

fn read_holder_summary_in(database: &mut LeaseDatabase, busy_timeout: Duration) -> Option<String> {
    let connection = database.connection(busy_timeout).ok()?;
    connection
        .query_row(
            "SELECT generation, owner_pid, owner_start_token, boot_id, expires_ms \
             FROM broker_lease WHERE singleton=1",
            [],
            |row| {
                Ok(format!(
                    "generation={} pid={} start_token={} boot_id={} expires_ms={}",
                    row.get::<_, u64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, u64>(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
}

/// Delete disposable coordination state under a separate OS file lock.
/// A contender rechecks the database after acquiring the lock because another
/// process may already have completed recovery.
///
/// `deadline` is the *acquisition's* absolute deadline (soldr#2478): the
/// public busy ceiling describes total wall-clock acquisition time, so
/// recovery must not open a second budget of its own. Lock polling and
/// jitter are clamped to the remaining budget, and once it is exhausted the
/// attributed timeout returns immediately — no diagnostic or validation
/// reads after expiry.
///
/// The caller's connection is closed first: it may point at the corrupt file,
/// and Windows refuses to delete a file that is still open.
fn recover_corrupt_database(
    database: &mut LeaseDatabase,
    deadline: Instant,
) -> std::io::Result<()> {
    database.close();
    let path = database.path.clone();
    let path = path.as_path();
    let recovery_timeout = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "corruption recovery lock was still held at the acquisition deadline",
        )
    };
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("lease database has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let lock_path = parent.join("broker-lease-recovery.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    let _guard = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(recovery_timeout());
        }
        match kernal_api::platform::fs::try_lock_exclusive(&lock) {
            Ok(guard) => break guard,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(full_jitter().min(remaining));
            }
            Err(error) => return Err(error),
        }
    };
    if Instant::now() >= deadline {
        return Err(recovery_timeout());
    }
    if database.connection(SQLITE_BUSY_TIMEOUT).is_ok() {
        return Ok(());
    }
    database.close();
    for candidate in [
        path.to_path_buf(),
        PathBuf::from(format!("{}-journal", path.display())),
        PathBuf::from(format!("{}-wal", path.display())),
        PathBuf::from(format!("{}-shm", path.display())),
    ] {
        if candidate.exists() {
            std::fs::remove_file(candidate)?;
        }
    }
    Ok(())
}

fn full_jitter() -> Duration {
    let mut random = [0_u8; 8];
    if kernal_api::random::SecureRandom::fill(&mut random).is_err() {
        return Duration::from_millis(JITTER_MIN_MS);
    }
    let span = JITTER_MAX_MS - JITTER_MIN_MS + 1;
    Duration::from_millis(JITTER_MIN_MS + u64::from_le_bytes(random) % span)
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn current_process_start_token() -> u64 {
    process_start_token(std::process::id()).unwrap_or_default()
}

fn process_start_token(pid: u32) -> Option<u64> {
    // Keep the on-disk lease token compatible with older Soldr processes.
    crate::platform::process::metadata::start_time_unix(pid)
}

fn process_matches(pid: u32, expected_start_token: u64) -> bool {
    if expected_start_token == 0 {
        return kernal_api::platform::process::is_alive(pid);
    }
    process_start_token(pid) == Some(expected_start_token)
}

#[cfg(test)]
#[path = "broker_lease_tests.rs"]
mod tests;
