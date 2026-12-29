//! Long-lived SQLite connections for the daemon's request handlers, used on
//! the blocking pool (soldr#2224, soldr#5149).
//!
//! A state-store operation is synchronous filesystem work: a contended
//! write can wait out the busy timeout and every commit is real I/O.
//! Calling it straight from an IPC handler parks a tokio **worker** thread
//! for that duration, starving every other connection the runtime is
//! serving, so every handler's state-DB touch runs on the blocking pool
//! through [`HandlePool::run`].
//!
//! The handlers used to open each database once per request (soldr#5149).
//! An open re-reads the schema and re-applies pragmas, and `builds.sqlite3`
//! had no other holder in the daemon, so every request's close was a
//! last-connection close that checkpointed the WAL: about 2000x a reused
//! write in strict durability (soldr#5148). [`RequestDbs`] now owns one
//! [`HandlePool`] per database for the daemon's life, following the
//! long-lived-owner pattern of `event_batcher` and `target_touch_batcher`.
//!
//! A pool hands a request an idle connection, or a [`Lease`] that opens one
//! lazily, and takes it back afterwards. The pool's lock covers only that
//! push and pop, never SQLite work, so concurrent requests still overlap as
//! WAL readers and no lock is held across a busy wait. A connection is
//! closed rather than returned when its work fails, and an idle one is
//! closed once it has gone unused for [`IDLE_CLOSE`], so a replaced or
//! removed database file is reopened instead of served from a stale handle.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cache_lib::state_db::{StateDb, StateDbError};
use crate::cache_lib::state_store::{
    idle_wal_checkpoint_passive_in, open_state_db_best_effort, open_targets_db_best_effort,
    BuildsDomain, CookDomain, DbDomain, DbPath, EventsDomain, StateDbHandle,
};
use crate::cache_lib::target_registry::{RegistryError, TargetRegistry};
use crate::daemon::db;
use crate::platform::sync::Mutex;

/// Run a non-blocking `PRAGMA wal_checkpoint(PASSIVE)` every N pooled
/// operations across all `RequestDbs` stores (soldr#5768 T6-1, soldr#5833
/// Adv-6.5) so sustained writes stay bounded even if a long-lived reader
/// briefly delays SQLite's built-in `wal_autocheckpoint`.
const PERIODIC_CHECKPOINT_EVERY_OPS: u64 = 64;

/// Idle connections kept per database. Handlers rarely overlap on one
/// database; the cap bounds what a burst leaves open.
const MAX_IDLE: usize = 4;

/// Close an idle connection after this long unused, matching
/// `target_touch_batcher`'s writer.
pub(crate) const IDLE_CLOSE: Duration = Duration::from_secs(30);

/// Opens one connection of a pool's database.
pub(crate) type Opener<T, E> = fn(&Path) -> Result<T, E>;

/// Periodic non-blocking maintenance hook executed on a pooled connection.
pub(crate) type MaintenanceHook<T> = fn(&T, &Path);

/// Connections to one database, reused across requests.
pub(crate) struct HandlePool<T, E> {
    path: PathBuf,
    open: Opener<T, E>,
    idle: Mutex<Vec<(T, Instant)>>,
    ops_completed: AtomicU64,
    periodic_maintenance: Option<(u64, MaintenanceHook<T>)>,
}

/// One request's use of a pooled connection. The connection opens on the
/// first [`Lease::get`] when the pool had none idle, and goes back to the
/// pool when the lease drops.
pub(crate) struct Lease<'a, T, E> {
    pool: &'a HandlePool<T, E>,
    handle: Option<T>,
}

impl<T, E> Lease<'_, T, E> {
    /// The leased connection. `&mut self`: the lease owns the connection it
    /// opens and returns it to the pool.
    pub(crate) fn get(&mut self) -> Result<&T, E> {
        if self.handle.is_none() {
            self.handle = Some((self.pool.open)(&self.pool.path)?);
        }
        Ok(self
            .handle
            .as_ref()
            .expect("lease handle was opened just above"))
    }

    /// Close the connection instead of returning it to the pool.
    fn discard(&mut self) {
        self.handle = None;
    }
}

impl<T, E> Drop for Lease<'_, T, E> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.pool.give_back(handle);
        }
    }
}

impl<T, E> HandlePool<T, E> {
    #[cfg(test)]
    pub(crate) fn new(path: PathBuf, open: Opener<T, E>) -> Arc<Self> {
        Arc::new(Self {
            path,
            open,
            idle: Mutex::new(Vec::new()),
            ops_completed: AtomicU64::new(0),
            periodic_maintenance: None,
        })
    }

    pub(crate) fn with_periodic_maintenance(
        path: PathBuf,
        open: Opener<T, E>,
        every_ops: u64,
        hook: MaintenanceHook<T>,
    ) -> Arc<Self> {
        Arc::new(Self {
            path,
            open,
            idle: Mutex::new(Vec::new()),
            ops_completed: AtomicU64::new(0),
            periodic_maintenance: (every_ops > 0).then_some((every_ops, hook)),
        })
    }

    /// Lease an idle connection, or an empty lease that opens on first use.
    pub(crate) fn lease(&self) -> Lease<'_, T, E> {
        let (handle, expired) = {
            let mut idle = self.idle.lock();
            let expired = take_expired(&mut idle, Instant::now());
            (idle.pop().map(|(handle, _)| handle), expired)
        };
        // Closing can checkpoint the WAL: never under the pool lock.
        drop(expired);
        Lease { pool: self, handle }
    }

    /// Run `work` on a leased connection on the calling thread. A failed
    /// `work` closes the connection rather than pooling it.
    pub(crate) fn run_blocking<R>(&self, work: impl FnOnce(&T) -> Result<R, E>) -> Result<R, E> {
        let mut lease = self.lease();
        let handle = lease.get()?;
        let result = work(handle);
        if result.is_ok() {
            if let Some((every_ops, hook)) = self.periodic_maintenance {
                let op = self.ops_completed.fetch_add(1, Ordering::Relaxed) + 1;
                if op.is_multiple_of(every_ops) {
                    hook(handle, &self.path);
                }
            }
        } else {
            lease.discard();
        }
        result
    }

    /// Close all currently idle connections outside the pool lock so idle
    /// maintenance (such as WAL truncation) is never pinned by stale handles
    /// (soldr#5833, Adv-6.3).
    #[expect(
        dead_code,
        reason = "soldr#5833 Adv-6.3 idle-handle drain hook for maintenance WAL truncation"
    )]
    pub(crate) fn close_idle_handles(&self) {
        let drained: Vec<_> = {
            let mut idle = self.idle.lock();
            std::mem::take(&mut *idle)
        };
        drop(drained);
    }

    /// Number of idle connections, for tests.
    #[cfg(test)]
    fn idle_count(&self) -> usize {
        self.idle.lock().len()
    }

    fn give_back(&self, handle: T) {
        let surplus = {
            let mut idle = self.idle.lock();
            if idle.len() < MAX_IDLE {
                idle.push((handle, Instant::now()));
                None
            } else {
                Some(handle)
            }
        };
        drop(surplus);
    }
}

impl<T, E> HandlePool<T, E>
where
    T: Send + 'static,
    E: From<std::io::Error> + Send + 'static,
{
    /// [`HandlePool::run_blocking`] on the blocking pool, so a contended
    /// database never parks a tokio worker.
    pub(crate) async fn run<R, F>(self: &Arc<Self>, work: F) -> Result<R, E>
    where
        R: Send + 'static,
        F: FnOnce(&T) -> Result<R, E> + Send + 'static,
    {
        let pool = Arc::clone(self);
        kernal_api::rt::tokio::task::spawn_blocking(move || pool.run_blocking(work))
            .await
            .map_err(|error| {
                // A panic or cancellation inside the blocking pool: the
                // operation did not happen and there is nothing to retry.
                E::from(std::io::Error::other(format!(
                    "state-store blocking task failed: {error}"
                )))
            })?
    }
}

/// Remove the idle connections unused for [`IDLE_CLOSE`] at `now`.
fn take_expired<T>(idle: &mut Vec<(T, Instant)>, now: Instant) -> Vec<(T, Instant)> {
    let (expired, fresh) = std::mem::take(idle)
        .into_iter()
        .partition(|(_, since)| now.saturating_duration_since(*since) >= IDLE_CLOSE);
    *idle = fresh;
    expired
}

/// The daemon's request-handler connections, one pool per database.
pub(crate) struct RequestDbs {
    /// `builds.sqlite3`.
    pub(crate) builds: Arc<HandlePool<StateDbHandle<BuildsDomain>, RegistryError>>,
    /// `events.sqlite3` reads. The event batcher owns the writer.
    pub(crate) events: Arc<HandlePool<StateDbHandle<EventsDomain>, RegistryError>>,
    /// `cook.sqlite3`.
    pub(crate) cook: Arc<HandlePool<StateDbHandle<CookDomain>, RegistryError>>,
    /// `targets.sqlite3` for the registry list and remove requests.
    pub(crate) targets: Arc<HandlePool<TargetRegistry, RegistryError>>,
    /// The CLI `state.sqlite3`.
    pub(crate) cli_state: Arc<HandlePool<StateDb, StateDbError>>,
}

/// Database files [`RequestDbs`] serves.
pub(crate) struct RequestDbPaths {
    pub(crate) builds: DbPath<BuildsDomain>,
    pub(crate) events: DbPath<EventsDomain>,
    pub(crate) cook: PathBuf,
    pub(crate) targets: PathBuf,
    pub(crate) cli_state: PathBuf,
}

impl RequestDbs {
    /// Pools for `paths`. Nothing opens until a request leases a connection.
    ///
    /// Every domain pool attaches a periodic yielding `PASSIVE` WAL checkpoint
    /// hook (soldr#5833, Adv-6.5) so sustained activity on any store cannot
    /// starve WAL checkpointing.
    pub(crate) fn new(paths: RequestDbPaths) -> Self {
        Self {
            builds: HandlePool::with_periodic_maintenance(
                paths.builds.as_path().to_path_buf(),
                open_builds,
                PERIODIC_CHECKPOINT_EVERY_OPS,
                checkpoint_domain_passive_hook::<BuildsDomain>,
            ),
            events: HandlePool::with_periodic_maintenance(
                paths.events.as_path().to_path_buf(),
                open_events,
                PERIODIC_CHECKPOINT_EVERY_OPS,
                checkpoint_domain_passive_hook::<EventsDomain>,
            ),
            cook: HandlePool::with_periodic_maintenance(
                paths.cook,
                crate::cache_lib::cook_index::open_handle,
                PERIODIC_CHECKPOINT_EVERY_OPS,
                checkpoint_domain_passive_hook::<CookDomain>,
            ),
            targets: HandlePool::with_periodic_maintenance(
                paths.targets,
                TargetRegistry::open,
                PERIODIC_CHECKPOINT_EVERY_OPS,
                checkpoint_targets_passive_hook,
            ),
            cli_state: HandlePool::with_periodic_maintenance(
                paths.cli_state,
                StateDb::open,
                PERIODIC_CHECKPOINT_EVERY_OPS,
                checkpoint_cli_state_passive_hook,
            ),
        }
    }

    /// Drop all idle pooled connections across all 5 stores so idle WAL
    /// truncation is not blocked by lingering pool handles (soldr#5833).
    #[expect(
        dead_code,
        reason = "soldr#5833 Adv-6.3 idle-handle drain hook for maintenance WAL truncation"
    )]
    pub(crate) fn close_idle_handles(&self) {
        self.builds.close_idle_handles();
        self.events.close_idle_handles();
        self.cook.close_idle_handles();
        self.targets.close_idle_handles();
        self.cli_state.close_idle_handles();
    }
}

fn periodic_checkpoint_should_yield() -> bool {
    crate::daemon::inflight_compiles::count() > 0
}

fn checkpoint_domain_passive_hook<D: DbDomain>(db: &StateDbHandle<D>, _path: &Path) {
    let _ = idle_wal_checkpoint_passive_in(db, &periodic_checkpoint_should_yield);
}

fn checkpoint_targets_passive_hook(_registry: &TargetRegistry, path: &Path) {
    if periodic_checkpoint_should_yield() {
        return;
    }
    if let Ok(handle) = open_targets_db_best_effort(path) {
        let _ = idle_wal_checkpoint_passive_in(&handle, &periodic_checkpoint_should_yield);
    }
}

fn checkpoint_cli_state_passive_hook(_state_db: &StateDb, path: &Path) {
    if periodic_checkpoint_should_yield() {
        return;
    }
    if let Ok(handle) = open_state_db_best_effort(path) {
        let _ = idle_wal_checkpoint_passive_in(&handle, &periodic_checkpoint_should_yield);
    }
}

fn open_builds(path: &Path) -> Result<StateDbHandle<BuildsDomain>, RegistryError> {
    db::open_handle(&DbPath::new(path.to_path_buf()))
}

fn open_events(path: &Path) -> Result<StateDbHandle<EventsDomain>, RegistryError> {
    db::open_events_handle(&DbPath::new(path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Calls that open a database per call. Handlers lease a pooled
    /// connection from [`RequestDbs`] instead (soldr#5149), and a path-taking
    /// `db::*` call would also run on a tokio worker (soldr#2224).
    const PER_REQUEST_OPENERS: &[&str] = &[
        "db::open_handle(",
        "db::open_events_handle(",
        "db::get_build(",
        "db::upsert_build(",
        "db::append_event(",
        "db::aggregate_session(",
        "db::finalize_build(",
        "db::list_builds(",
        "db::list_slow_builds(",
        "db::list_events_for_session(",
        "db::prune_events_older_than(",
        "db::mark_archives_unavailable(",
        "db::clear_legacy_archive_paths(",
        "StateDb::open(",
        "TargetRegistry::open(",
        "cook_index::open_handle(",
        "cook_index::upsert(",
        "cook_index::touch(",
        "cook_index::stats(",
    ];

    static OPENS: AtomicUsize = AtomicUsize::new(0);

    fn counting_open(_path: &Path) -> Result<usize, std::io::Error> {
        Ok(OPENS.fetch_add(1, Ordering::SeqCst))
    }

    #[test]
    fn pool_reuses_one_connection_across_sequential_requests() {
        let pool = HandlePool::new(PathBuf::from("unused"), counting_open);
        // Each open yields a distinct counter value, so equal values mean
        // one connection served both requests.
        let first = pool.run_blocking(|handle| Ok(*handle)).unwrap();
        let second = pool.run_blocking(|handle| Ok(*handle)).unwrap();
        assert_eq!(
            first, second,
            "the second request reused the first connection"
        );
        assert_eq!(pool.idle_count(), 1);
    }

    #[test]
    fn pool_closes_a_connection_whose_work_failed() {
        let pool = HandlePool::new(PathBuf::from("unused"), counting_open);
        let failed: Result<(), std::io::Error> =
            pool.run_blocking(|_| Err(std::io::Error::other("busy")));
        assert!(failed.is_err());
        assert_eq!(pool.idle_count(), 0, "a failed connection is not pooled");
    }

    #[test]
    fn pool_opens_one_connection_per_concurrent_lease() {
        let pool = HandlePool::new(PathBuf::from("unused"), counting_open);
        let mut first = pool.lease();
        let mut second = pool.lease();
        assert_ne!(*first.get().unwrap(), *second.get().unwrap());
        drop(first);
        drop(second);
        assert_eq!(pool.idle_count(), 2);
    }

    #[test]
    fn idle_connections_expire_after_idle_close() {
        let start = Instant::now();
        let mut idle = vec![(1_u8, start), (2_u8, start + IDLE_CLOSE)];
        let expired = take_expired(&mut idle, start + IDLE_CLOSE);
        assert_eq!(expired.iter().map(|(h, _)| *h).collect::<Vec<_>>(), [1]);
        assert_eq!(idle.iter().map(|(h, _)| *h).collect::<Vec<_>>(), [2]);
    }

    /// Drop every `#[cfg(test)]` item. rustfmt puts the closing brace of a
    /// top-level item in column 0, which makes the end unambiguous.
    fn strip_test_items(source: &str) -> String {
        let mut kept = String::new();
        let mut skipping = false;
        for line in source.lines() {
            if !skipping && line.trim_start() == "#[cfg(test)]" && !line.starts_with(' ') {
                skipping = true;
                continue;
            }
            if skipping {
                if line == "}" {
                    skipping = false;
                }
                continue;
            }
            kept.push_str(line);
            kept.push('\n');
        }
        kept
    }

    // soldr#2224 acceptance: no SQLite DB open runs on a tokio worker,
    // and soldr#5149: no handler opens a database per request.
    //
    // The IPC handlers are `async`, so a sync `db::*` call in one runs on
    // the worker that is polling the connection. Those calls are not
    // "short transactions": a SQLite write waits up to 5 s for another
    // transaction to release its writer lock, which parks the worker and
    // stalls every other connection the runtime is serving — the very
    // thing soldr#1669 moved the event batcher's writes to avoid.
    //
    // Textual, because the property is about which module a handler
    // reaches for, and that is exactly what the reviewer would check.
    #[test]
    fn handlers_lease_pooled_connections() {
        let handler_sources = [
            (
                "server handlers",
                concat!(
                    include_str!("server.rs"),
                    include_str!("server_runtime.rs"),
                    include_str!("server_accept.rs"),
                    include_str!("server_dispatch.rs"),
                    include_str!("server_compile.rs")
                ),
            ),
            ("build_session_ops.rs", include_str!("build_session_ops.rs")),
        ];
        for (name, source) in handler_sources {
            let code_only = strip_test_items(source);
            // A scan over accidentally-empty input passes vacuously, which
            // is the one way this guard could quietly stop guarding.
            assert!(
                code_only.contains("dbs."),
                "{name}: the test-stripped source lost its handler code, so the \
                 scan below would prove nothing"
            );
            for (number, line) in code_only.lines().enumerate() {
                let code = line.split("//").next().unwrap_or(line);
                for opener in PER_REQUEST_OPENERS {
                    assert!(
                        !code.contains(opener),
                        "{name} calls `{opener}` (line {} of the test-stripped source), \
                         which opens a database per request. Lease a pooled connection \
                         from `RequestDbs` with `run` and call the `_in` variant \
                         (soldr#2224, soldr#5149).\n  {line}",
                        number + 1,
                    );
                }
            }
        }
    }

    #[test]
    fn strip_test_items_removes_whole_cfg_test_blocks() {
        let source =
            "fn keep() {}\n#[cfg(test)]\nmod tests {\n    fn drop_me() {}\n}\nfn also_keep() {}\n";
        let stripped = strip_test_items(source);
        assert!(stripped.contains("fn keep()"));
        assert!(stripped.contains("fn also_keep()"));
        assert!(!stripped.contains("drop_me"));
    }

    /// RED -> GREEN for soldr#5768 (T6-1): pooled `RequestDbs.builds` keeps
    /// `builds.sqlite3-wal` bounded under sustained writes via bounded
    /// autocheckpoint + periodic PASSIVE checkpoints without `SQLITE_BUSY`.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn builds_pool_keeps_wal_bounded_under_sustained_writes() {
        use crate::cache_lib::state_store::WAL_JOURNAL_SIZE_LIMIT_BYTES;
        use crate::daemon::protocol::BuildRecord;

        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let builds_path = crate::cache_lib::builds_db(&paths);
        let dbs = RequestDbs::new(RequestDbPaths {
            builds: builds_path.clone(),
            events: crate::cache_lib::events_db(&paths),
            cook: crate::cache_lib::cook_db_path(&paths),
            targets: crate::cache_lib::targets_db_path(&paths),
            cli_state: crate::cache_lib::state_db_path(&paths),
        });
        let _lease = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 77)
            .expect("build lease");

        let padding = "r".repeat(2_048);
        for i in 0..400_u64 {
            let repo = format!("/{padding}/repo-{i}");
            dbs.builds
                .run(move |db| {
                    db::upsert_build_in(
                        db,
                        &BuildRecord {
                            session_id: i + 1,
                            repo_root: repo,
                            started_at_ms: 1_000 + i as i64,
                            ended_at_ms: Some(2_000 + i as i64),
                            exit_code: Some(0),
                            total_wall_ms: Some(1_000),
                            crate_count: 10,
                            slowest_crate_us: Some(500),
                            slowest_crate_name: Some("demo".into()),
                            cache_summary: None,
                            log_paths: None,
                            miss_reasons: Vec::new(),
                        },
                    )
                })
                .await
                .expect("upsert build");
        }
        assert!(dbs
            .builds
            .run(|db| idle_wal_checkpoint_passive_in(db, &|| false).map_err(RegistryError::from))
            .await
            .expect("passive ckpt"));

        let wal_path = dir.path().join("soldr").join("builds.sqlite3-wal");
        let wal_len = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_len <= WAL_JOURNAL_SIZE_LIMIT_BYTES as u64,
            "builds.sqlite3-wal must stay bounded <= 16 MiB under build_active, got {wal_len}"
        );
    }
}
