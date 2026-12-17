//! Persistent affinity and accounting for the trusted remote runner.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, OptionalExtension};

use crate::cache_lib::sqlite_open::WalReadWriteConn;

use super::manifest::Manifest;
use super::wire::Start;

const GIB: u64 = 1024 * 1024 * 1024;
const MINIMUM_FREE: u64 = 5 * GIB;
const BYTES_PER_AUTO_SLOT: u64 = 32 * GIB;
const SLOTS_SCHEMA_VERSION: i32 = 1;

struct ActiveSlot {
    db_path: PathBuf,
    session: String,
    slot: i64,
}

pub(super) struct Lease {
    active: Option<ActiveSlot>,
    pub(super) slot: i64,
    pub(super) workspace: PathBuf,
}

fn open_slots_db(db_path: &Path) -> io::Result<WalReadWriteConn> {
    crate::cache_lib::sqlite_open::open_with_setup_or_recover(
        db_path,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |db| {
            db.execute_batch("PRAGMA synchronous=NORMAL;")?;
            let uv: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            let mode: String = db.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            if uv == SLOTS_SCHEMA_VERSION && mode.eq_ignore_ascii_case("wal") {
                return Ok(());
            }
            let page_count: i64 = db.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            if page_count == 0 {
                db.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
            }
            if !mode.eq_ignore_ascii_case("wal") {
                let _switched: String =
                    db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            }
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS slots (
                   id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, repository TEXT NOT NULL,
                   generation TEXT NOT NULL, last_use INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS builds (
                   session TEXT PRIMARY KEY, slot_id INTEGER NOT NULL, user_id TEXT NOT NULL,
                   repository TEXT NOT NULL, started INTEGER NOT NULL, finished INTEGER,
                   exit_code INTEGER
                 );",
            )?;
            db.execute_batch(&format!("PRAGMA user_version = {SLOTS_SCHEMA_VERSION};"))?;
            Ok(())
        },
    )
    .map_err(io::Error::other)
}

fn commit_slot_assignment(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    slot: i64,
    user: &str,
    repo: &str,
    generation: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO slots VALUES (?1, ?2, ?3, ?4,
           (SELECT COALESCE(MAX(last_use), 0) + 1 FROM slots))
         ON CONFLICT (id) DO UPDATE SET user_id = excluded.user_id,
           repository = excluded.repository, generation = excluded.generation,
           last_use = excluded.last_use",
        params![slot, user, repo, generation],
    )?;
    tx.execute(
        "INSERT INTO builds VALUES (?1, ?2, ?3, ?4, unixepoch(), NULL, NULL)",
        params![id, slot, user, repo],
    )?;
    Ok(())
}

impl Lease {
    /// The caller holds the runner's OS build lock for this lease's lifetime.
    pub(super) fn acquire(
        root: &Path,
        id: &str,
        manifest: &Manifest,
        limit: Option<u32>,
    ) -> io::Result<Self> {
        let (limit, reserve) = match limit {
            Some(limit) => (limit, MINIMUM_FREE),
            None => {
                let total = kernal_api::platform::resources::total_space(root)?;
                (auto_slot_limit(total), disk_reserve(total))
            }
        };
        Self::acquire_with_space_check(root, id, manifest, limit, || reserve_space(root, reserve))
    }

    fn acquire_with_space_check(
        root: &Path,
        id: &str,
        manifest: &Manifest,
        limit: u32,
        check_space: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Self> {
        let db_path = root.join("slots.sqlite3");
        let db = open_slots_db(&db_path)?;
        let user = manifest.user();
        let repo = manifest.repository();
        // Step 1 (soldr#5082): short write txn cleans interrupted builds and
        // commits immediately on affinity hit without any filesystem I/O.
        let fast_hit: Option<(i64, String)> = crate::cache_lib::sqlite_open::retry_write_txn(
            &db,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                tx.execute_batch(
                    "DELETE FROM slots WHERE generation IN (
                       SELECT slots.generation FROM slots JOIN builds ON builds.slot_id = slots.id
                       WHERE builds.finished IS NULL
                     );
                     UPDATE builds SET finished = unixepoch() WHERE finished IS NULL;",
                )?;
                tx.execute("DELETE FROM slots WHERE id > ?1", [limit])?;
                let affinity: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT id, generation FROM slots WHERE user_id = ?1 AND repository = ?2",
                        params![user, repo],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if let Some((slot, generation)) = affinity {
                    commit_slot_assignment(tx, id, slot, &user, &repo, &generation)?;
                    Ok(Some((slot, generation)))
                } else {
                    Ok(None)
                }
            },
        )
        .map_err(io::Error::other)?;

        let (slot, generation) = if let Some(hit) = fast_hit {
            hit
        } else {
            // Step 2: run space check and generation directory creation
            // completely outside any SQLite transaction (soldr#5082).
            check_space()?;
            let prepared_generation = create_generation(root, manifest)?;
            let mut slot_choice_err: Option<io::Error> = None;
            let assigned = crate::cache_lib::sqlite_open::retry_write_txn(
                &db,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
                |tx| {
                    let affinity: Option<(i64, String)> = tx
                        .query_row(
                            "SELECT id, generation FROM slots WHERE user_id = ?1 AND repository = ?2",
                            params![user, repo],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    let (slot, generation, used_prepared) =
                        if let Some((slot, generation)) = affinity {
                            (slot, generation, false)
                        } else {
                            match choose_slot(tx, limit) {
                                Ok(slot) => (slot, prepared_generation.clone(), true),
                                Err(err) => {
                                    slot_choice_err = Some(err);
                                    return Ok(None);
                                }
                            }
                        };
                    commit_slot_assignment(tx, id, slot, &user, &repo, &generation)?;
                    Ok(Some((slot, generation, used_prepared)))
                },
            );
            let (slot, generation, used_prepared) = match assigned {
                Ok(Some(res)) => res,
                Ok(None) => {
                    let _ = fs::remove_dir(root.join(&prepared_generation));
                    return Err(slot_choice_err
                        .unwrap_or_else(|| io::Error::other("failed to choose remote slot")));
                }
                Err(err) => {
                    let _ = fs::remove_dir(root.join(&prepared_generation));
                    return Err(io::Error::other(err));
                }
            };
            if !used_prepared {
                let _ = fs::remove_dir(root.join(&prepared_generation));
            }
            (slot, generation)
        };
        // Drop the SQLite handle immediately so the lease does not pin a WAL
        // reader/connection for the entire multi-minute build (soldr#5082).
        drop(db);
        let lease = Self {
            active: Some(ActiveSlot {
                db_path,
                session: id.to_owned(),
                slot,
            }),
            slot,
            workspace: if generation.contains('/') {
                root.join(generation)
            } else {
                root.join("slots").join(generation)
            },
        };
        fs::create_dir_all(&lease.workspace)?;
        Ok(lease)
    }

    fn finish_active(active: &ActiveSlot, exit_code: Option<i32>) -> io::Result<()> {
        let db = open_slots_db(&active.db_path)?;
        db.write_txn(crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT, |tx| {
            let updated = tx.execute(
                "UPDATE builds SET finished = unixepoch(), exit_code = ?1
                     WHERE session = ?2 AND finished IS NULL",
                params![exit_code, active.session],
            )?;
            if updated != 0 && exit_code.is_none() {
                tx.execute("DELETE FROM slots WHERE id = ?1", [active.slot])?;
            }
            Ok(())
        })
        .map_err(io::Error::other)
    }

    /// Consume this active lease and record its completion (soldr#5130).
    ///
    /// Taking `self` by value makes double-finish a compile error and leaves
    /// `self.active == None` so [`Drop`] is statically a zero-open no-op.
    pub(super) fn finish(mut self, exit_code: Option<i32>) -> io::Result<()> {
        if let Some(active) = self.active.take() {
            Self::finish_active(&active, exit_code)?;
        }
        Ok(())
    }
}

fn format_utc_compact(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let secs_of_day = unix_seconds.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm (Gregorian UTC calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}")
}

fn create_generation(root: &Path, manifest: &Manifest) -> io::Result<String> {
    let prefix = format!("github/repo/{}", manifest.repository_slug());
    fs::create_dir_all(root.join(&prefix))?;
    let branch = manifest.branch_component();
    let commit = manifest.commit();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let seconds = i64::try_from(now.as_secs()).map_err(io::Error::other)?;
    let date = format_utc_compact(seconds);
    for fraction in now.subsec_nanos()..1_000_000_000 {
        let generation = format!("{prefix}/{date}.{fraction:09}Z_{branch}_{commit}");
        #[expect(
            clippy::create_dir,
            reason = "atomic unique timestamped slot-generation directory allocation retries on AlreadyExists"
        )]
        match fs::create_dir(root.join(&generation)) {
            Ok(()) => return Ok(generation),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "remote slot allocation timestamp is exhausted",
    ))
}

fn reserve_space(root: &Path, reserve: u64) -> io::Result<()> {
    // Reflinks make the seed cheap, but each compile can dirty private blocks.
    let available = kernal_api::platform::resources::available_space(root)?;
    if available < reserve {
        return Err(io::Error::other(format!(
            "remote slot allocation needs {reserve} bytes of free disk headroom; {available} available"
        )));
    }
    Ok(())
}

fn disk_reserve(total: u64) -> u64 {
    (total / 20).max(MINIMUM_FREE)
}

/// The warm-slot count [`Lease::acquire`] enforces under `configured`; `None` when `--slots 0` turns slots off.
pub(super) fn effective_limit(root: &Path, configured: Option<u32>) -> io::Result<Option<u32>> {
    match configured {
        Some(0) => Ok(None),
        Some(limit) => Ok(Some(limit)),
        None => kernal_api::platform::resources::total_space(root)
            .map(|total| Some(auto_slot_limit(total))),
    }
}

fn auto_slot_limit(total: u64) -> u32 {
    (total / BYTES_PER_AUTO_SLOT).clamp(1, 1024) as u32
}

fn choose_slot(tx: &rusqlite::Transaction<'_>, limit: u32) -> io::Result<i64> {
    let vacant = tx
        .query_row(
            "WITH RECURSIVE numbers(id) AS (
               SELECT 1 UNION ALL SELECT id+1 FROM numbers WHERE id < ?1
             )
             SELECT id FROM numbers WHERE id NOT IN (SELECT id FROM slots) LIMIT 1",
            [limit],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    match vacant {
        Some(slot) => Ok(slot),
        None => tx
            .query_row(
                "SELECT id FROM slots ORDER BY last_use, id LIMIT 1",
                [],
                |row| row.get(0),
            )
            .map_err(io::Error::other),
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        if let Err(error) = Self::finish_active(&active, None) {
            eprintln!(
                "soldr remote: failed to close slot session {}: {error}",
                active.session
            );
        }
    }
}

type FileStamp = (u64, SystemTime, Option<SystemTime>);

fn output_files(source: &Path) -> io::Result<BTreeMap<PathBuf, FileStamp>> {
    let mut files = BTreeMap::new();
    for entry in kernal_api::fs::DirectoryWalk::new(source.to_path_buf()).walk() {
        let entry = entry?;
        if entry.depth() > 0 && entry.is_file() {
            let path = entry.into_path();
            let metadata = fs::metadata(&path)?;
            let relative = path.strip_prefix(source).map_err(io::Error::other)?;
            files.insert(
                relative.to_owned(),
                (
                    metadata.len(),
                    metadata.modified()?,
                    metadata.created().ok(),
                ),
            );
        }
    }
    Ok(files)
}

pub(super) struct OutputChanges {
    source: PathBuf,
    marker: PathBuf,
    before: BTreeMap<PathBuf, FileStamp>,
    previous: BTreeMap<PathBuf, FileStamp>,
}

impl OutputChanges {
    pub(super) fn capture(workspace: &Path, request: &Start) -> io::Result<Self> {
        let inputs = serde_json::to_vec(&(&request.commit, request.action, &request.args))?;
        let invocation = super::snapshot::digest(&inputs);
        let source = workspace.join("output");
        let marker = workspace.join("published-outputs").join(invocation);
        let previous = match fs::read(&marker) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        let before = output_files(&source)?;
        Ok(Self {
            source,
            marker,
            before,
            previous,
        })
    }

    pub(super) fn publish(self, output: &Path, succeeded: bool) -> io::Result<()> {
        let mut published = BTreeMap::new();
        if succeeded {
            for (relative, stamp) in output_files(&self.source)? {
                let changed = self.before.get(&relative) != Some(&stamp);
                let replay = self.previous.get(&relative) == Some(&stamp);
                if changed || replay {
                    let source = self.source.join(&relative);
                    let target = output.join(&relative);
                    fs::create_dir_all(super::server::parent(&target)?)?;
                    reflink(&source, &target)?;
                    fs::set_permissions(&target, fs::metadata(&source)?.permissions())?;
                    published.insert(relative, stamp);
                }
            }
        }
        let parent = super::server::parent(&self.marker)?;
        fs::create_dir_all(parent)?;
        let staging = kernal_api::fs::TemporaryFile::new_in(parent)?;
        serde_json::to_writer(staging.as_file(), &published)?;
        staging.persist(self.marker)?;
        Ok(())
    }
}

pub(super) fn reflink(source: &Path, destination: &Path) -> io::Result<()> {
    crate::platform::fs::reflink::reflink_file(source, destination).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "remote slots require a reflink-capable runner volume: {}: {error}",
                destination.display()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_build::manifest;

    fn claim(root: &Path, session: &str, user: u32, limit: u32) -> Lease {
        let commit = "a".repeat(40);
        let bytes = serde_json::to_vec(&serde_json::json!({
            "github": {"url": "https://github.com/forge-ci/soldr"},
            "user_id": user,
            "parent-commit-hash": null,
            "parent-branch": "release/stable",
            "last-commit-hash": commit,
        }))
        .unwrap();
        let manifest = manifest::decode(Some(&bytes), &commit).unwrap().unwrap();
        Lease::acquire_with_space_check(root, session, &manifest, limit, || Ok(())).unwrap()
    }

    #[test]
    fn returning_user_reuses_generation_and_evicted_user_gets_clean_slot() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let original = claim(root.path(), "first", 1234, 4);
        let workspace = original.workspace.clone();
        assert_eq!(
            workspace.parent().unwrap(),
            root.path().join("github/repo/forge-ci/soldr")
        );
        let name = workspace.file_name().unwrap().to_str().unwrap();
        let (date, suffix) = name.split_once('_').unwrap();
        assert_eq!(date.len(), 26);
        assert!(date.ends_with('Z'));
        assert_eq!(suffix, format!("release%2Fstable_{}", "a".repeat(40)));
        let slot = original.slot;
        fs::write(workspace.join("marker"), "previous user data").unwrap();
        original.finish(Some(0)).unwrap();

        let reused = claim(root.path(), "second", 1234, 4);
        assert_eq!(reused.workspace, workspace);
        reused.finish(Some(0)).unwrap();

        for user in 0..3 {
            claim(root.path(), &user.to_string(), user, 4)
                .finish(Some(0))
                .unwrap();
        }
        let reassigned = claim(root.path(), "new", 4321, 4);
        assert_eq!(reassigned.slot, slot);
        assert_ne!(reassigned.workspace, workspace);
        assert!(!reassigned.workspace.join("marker").exists());
    }

    #[test]
    fn disk_reserve_scales_with_volume_capacity() {
        assert_eq!(disk_reserve(64 * GIB), 5 * GIB);
        assert_eq!(disk_reserve(2 * 1024 * GIB), 2 * 1024 * GIB / 20);
        assert_eq!(auto_slot_limit(8 * GIB), 1);
        assert_eq!(auto_slot_limit(2 * 1024 * GIB), 64);
        assert_eq!(auto_slot_limit(u64::MAX), 1024);
    }

    #[test]
    fn effective_limit_matches_what_acquire_enforces() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert_eq!(effective_limit(root.path(), Some(0)).unwrap(), None);
        assert_eq!(effective_limit(root.path(), Some(7)).unwrap(), Some(7));
        let total = kernal_api::platform::resources::total_space(root.path()).unwrap();
        assert_eq!(
            effective_limit(root.path(), None).unwrap(),
            Some(auto_slot_limit(total))
        );
    }

    #[test]
    fn auto_policy_allocates_past_the_old_fixed_pool_size() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let limit = auto_slot_limit(256 * GIB);
        for user in 1..=6 {
            let lease = claim(root.path(), &user.to_string(), user, limit);
            assert_eq!(lease.slot, i64::from(user));
            lease.finish(Some(0)).unwrap();
        }
    }

    #[test]
    fn concurrent_cold_slot_acquires_never_fail_with_sqlite_busy() {
        use std::sync::Arc;

        const ROUNDS: usize = 4;
        const THREADS: usize = 8;

        for round in 0..ROUNDS {
            let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let root_path = root.path().to_path_buf();
            let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for thread_idx in 0..THREADS {
                let root_path = root_path.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    let commit = "a".repeat(40);
                    let bytes = serde_json::to_vec(&serde_json::json!({
                        "github": {"url": "https://github.com/forge-ci/soldr"},
                        "user_id": thread_idx as u32,
                        "parent-commit-hash": null,
                        "parent-branch": "main",
                        "last-commit-hash": commit,
                    }))
                    .unwrap();
                    let manifest = manifest::decode(Some(&bytes), &commit).unwrap().unwrap();
                    barrier
                        .wait_for(crate::platform::wait::HELPER_JOIN)
                        .expect("barrier wait");
                    let lease = Lease::acquire_with_space_check(
                        &root_path,
                        &format!("session-{round}-{thread_idx}"),
                        &manifest,
                        16,
                        || Ok(()),
                    )
                    .map_err(|error| (round, thread_idx, error))?;
                    lease
                        .finish(Some(0))
                        .map_err(|error| (round, thread_idx, error))
                }));
            }
            for handle in handles {
                if let Err((round, thread_idx, error)) =
                    crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                        .expect("slot worker must join within budget")
                {
                    panic!(
                        "concurrent slots::Lease::acquire failed \
                         (round {round}, thread {thread_idx}): {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn space_check_runs_outside_sqlite_write_transaction() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let commit = "b".repeat(40);
        let bytes = serde_json::to_vec(&serde_json::json!({
            "github": {"url": "https://github.com/forge-ci/soldr"},
            "user_id": 77_u32,
            "parent-commit-hash": null,
            "parent-branch": "main",
            "last-commit-hash": commit,
        }))
        .unwrap();
        let manifest = manifest::decode(Some(&bytes), &commit).unwrap().unwrap();
        let db_path = root.path().join("slots.sqlite3");

        let lease = Lease::acquire_with_space_check(root.path(), "s-1", &manifest, 4, || {
            // While `check_space` runs, NO SQLite write transaction may be held
            // open on `slots.sqlite3` (soldr#5082).
            let mut peer =
                crate::cache_lib::sqlite_open::open_read_write(&db_path, std::time::Duration::ZERO)
                    .expect("open peer");
            let tx = peer
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .expect("SQLite write lock must NOT be held during check_space()");
            drop(tx);
            Ok(())
        })
        .expect("acquire lease");
        lease.finish(Some(0)).expect("finish lease");
    }

    #[test]
    fn drop_after_finish_skips_slots_db_reopen_and_drop_without_finish_cleans_slot() {
        // Case 1: finish() consumes the Lease and leaves `active == None`, so
        // Drop is a zero-open no-op (soldr#5097, soldr#5130) and the completed
        // row preserves `exit_code = 0` plus its slot affinity.
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let db_path = root.path().join("slots.sqlite3");
        let lease = claim(root.path(), "finished-session", 42, 4);
        lease.finish(Some(0)).expect("explicit finish");
        let db_done = open_slots_db(&db_path).expect("open slots db");
        let (done_finished, done_exit_code): (Option<i64>, Option<i32>) = db_done
            .query_row(
                "SELECT finished, exit_code FROM builds WHERE session = 'finished-session'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read finished row");
        let done_slots: i64 = db_done
            .query_row("SELECT COUNT(*) FROM slots", [], |r| r.get(0))
            .expect("count slots");
        assert!(done_finished.is_some());
        assert_eq!(done_exit_code, Some(0));
        assert_eq!(done_slots, 1, "Drop after finish() must not clear slot");

        // Case 2: dropping an unfinished Lease still executes finish(None),
        // marking the build finished with NULL exit_code and removing its slot.
        let root2 = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let db_path2 = root2.path().join("slots.sqlite3");
        let unfinished = claim(root2.path(), "aborted-session", 43, 4);
        drop(unfinished);
        let db = open_slots_db(&db_path2).expect("reopen slots db");
        let slot_count: i64 = db
            .query_row("SELECT COUNT(*) FROM slots", [], |r| r.get(0))
            .expect("count slots");
        let (finished, exit_code): (Option<i64>, Option<i32>) = db
            .query_row(
                "SELECT finished, exit_code FROM builds WHERE session = 'aborted-session'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("read build row");
        assert_eq!(slot_count, 0, "unfinished drop must release slot row");
        assert!(finished.is_some(), "unfinished drop must stamp finished");
        assert_eq!(exit_code, None);
    }
}
