//! Daemon-private `zackees/fjall` KV backend for per-unit memory history
//! (`~/.soldr/unit-memory-kv/`).
//!
//! Moves the high-churn `unit_memory_history` table completely out of SQLite so
//! per-compile memory telemetry never contends with `telemetry.sqlite3`,
//! `targets.sqlite3`, or `cook.sqlite3`.
//!
//! Safety invariants (mirroring zccache's `#4705` / `#4770` / `#4787` contract):
//! - `index_block_pinning_policy = PinningPolicy::all(false)` and
//!   `filter_block_pinning_policy = PinningPolicy::all(false)` so all index and
//!   bloom memory stays bounded inside `cache_size` (4 MiB).
//! - `CompressionType::Lz4` on data blocks.
//! - `manual_journal_persist = true` with `PersistMode::Buffer` on writes (zero
//!   hot-path `fsync`).
//! - Pre-open CWD probe (`#4787`), structural directory validation (`#4770`),
//!   and `catch_unwind` panic firewall with automatic quarantine-and-recreate
//!   when the on-disk directory is corrupt (unit memory history is rebuildable).

use std::io;
use std::path::{Path, PathBuf};

use fjall::config::{CompressionPolicy, PinningPolicy};
use fjall::{CompressionType, Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use prost::Message;

use crate::core::wire::{prost_tagged_bytes, proto::WireUnitMemory, REDB_TAG_PROST};
use crate::daemon::unit_memory_history::UnitMemory;

const KS_UNIT_MEMORY: &str = "unit_memory_v1";
const UNIT_MEMORY_CACHE_SIZE_BYTES: u64 = 4 * 1024 * 1024;
const UNIT_MEMORY_MAX_JOURNAL_VALUE_BYTES: usize = 1024 * 1024;

/// Daemon-private Fjall KV store holding `<unit_key> -> [0x01][WireUnitMemory]`.
pub struct UnitMemoryKv {
    dir: PathBuf,
    db: Database,
    ks: Keyspace,
}

fn bounded_keyspace_options() -> KeyspaceCreateOptions {
    let mut opts = KeyspaceCreateOptions::default();
    opts.index_block_pinning_policy = PinningPolicy::all(false);
    opts.filter_block_pinning_policy = PinningPolicy::all(false);
    opts.data_block_compression_policy = CompressionPolicy::all(CompressionType::Lz4);
    opts
}

fn decode_value(bytes: &[u8]) -> io::Result<UnitMemory> {
    let Some((&REDB_TAG_PROST, body)) = bytes.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unit_memory_history row is not a tagged prost row",
        ));
    };
    let wire = WireUnitMemory::decode(body)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(UnitMemory {
        peak_rss_bytes: wire.peak_rss_bytes,
        tree_peak_rss_bytes: wire.tree_peak_rss_bytes,
        updated_ms: wire.updated_ms,
        samples: wire.samples,
    })
}

fn encode_value(unit: UnitMemory) -> Vec<u8> {
    prost_tagged_bytes(&WireUnitMemory {
        peak_rss_bytes: unit.peak_rss_bytes,
        tree_peak_rss_bytes: unit.tree_peak_rss_bytes,
        updated_ms: unit.updated_ms,
        samples: unit.samples,
    })
}

impl UnitMemoryKv {
    /// Open or create the Fjall store at `dir` without auto-quarantine.
    pub fn open(dir: &Path) -> io::Result<Self> {
        ensure_process_cwd_valid(dir)?;
        let fresh_dir = !dir.exists();
        std::fs::create_dir_all(dir)?;
        if fresh_dir {
            // soldr#5833 (Adv-6.1): set Btrfs FS_NOCOW_FL on a newly created
            // dedicated Fjall KV directory so journal/SST writes inherit +C
            // without affecting sibling reflinkable directories.
            let _ = soldr_platform::fs::page_cache::try_set_nocow_on_empty_dir_or_file(dir);
        }
        validate_existing_fjall_dir(dir)?;
        let dir_buf = dir.to_path_buf();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || -> io::Result<Self> {
            let db = Database::builder(&dir_buf)
                .cache_size(UNIT_MEMORY_CACHE_SIZE_BYTES)
                .max_journal_value_bytes(Some(UNIT_MEMORY_MAX_JOURNAL_VALUE_BYTES))
                .manual_journal_persist(true)
                .open()
                .map_err(fjall_err)?;
            let ks = db
                .keyspace(KS_UNIT_MEMORY, bounded_keyspace_options)
                .map_err(fjall_err)?;
            Ok(Self {
                dir: dir_buf,
                db,
                ks,
            })
        })) {
            Ok(result) => result,
            Err(payload) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unit-memory fjall store panicked during open at {}: {}",
                    dir.display(),
                    panic_payload_message(payload)
                ),
            )),
        }
    }

    /// Open `dir`, quarantining and recreating it cleanly if existing on-disk
    /// Fjall files are corrupt (`#4770`). CWD failures are returned directly.
    pub fn open_or_recover(dir: &Path) -> io::Result<Self> {
        ensure_process_cwd_valid(dir)?;
        match Self::open(dir) {
            Ok(store) => Ok(store),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                kernal_api::log::tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "quarantining corrupt unit-memory-kv directory and recreating"
                );
                let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(dir);
                Self::open(dir)
            }
            Err(err) => Err(err),
        }
    }

    /// Directory backing this store.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Look up one unit's stored peak memory.
    pub fn lookup(&self, unit_key: &str) -> io::Result<Option<UnitMemory>> {
        let Some(slice) = self.ks.get(unit_key.as_bytes()).map_err(fjall_err)? else {
            return Ok(None);
        };
        decode_value(slice.as_ref()).map(Some)
    }

    /// Record a single measurement and persist to OS page cache (`PersistMode::Buffer`).
    pub fn record(
        &self,
        unit_key: &str,
        peak_rss_bytes: u64,
        tree_peak_rss_bytes: u64,
        now_ms: i64,
    ) -> io::Result<()> {
        self.record_batch(&[(
            unit_key.to_string(),
            peak_rss_bytes,
            tree_peak_rss_bytes,
            now_ms,
        )])
    }

    /// Record a batch of measurements and flush once with `PersistMode::Buffer`.
    pub fn record_batch(&self, batch: &[(String, u64, u64, i64)]) -> io::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        for (unit_key, peak_rss_bytes, tree_peak_rss_bytes, now_ms) in batch {
            let existing = self.ks.get(unit_key.as_bytes()).map_err(fjall_err)?;
            let samples = existing
                .as_deref()
                .map(decode_value)
                .and_then(Result::ok)
                .map_or(0, |unit| unit.samples)
                .saturating_add(1);
            let bytes = encode_value(UnitMemory {
                peak_rss_bytes: *peak_rss_bytes,
                tree_peak_rss_bytes: *tree_peak_rss_bytes,
                updated_ms: *now_ms,
                samples,
            });
            self.ks
                .insert(unit_key.as_bytes(), bytes)
                .map_err(fjall_err)?;
        }
        self.persist_buffer()
    }

    /// Flush buffered journal bytes to the OS page cache (no `fsync`).
    pub fn persist_buffer(&self) -> io::Result<()> {
        self.db.persist(PersistMode::Buffer).map_err(fjall_err)
    }

    /// Load every decodable unit row, skipping corrupt entries without failing.
    pub fn load_all(&self) -> io::Result<Vec<(String, UnitMemory)>> {
        let mut units = Vec::new();
        for guard in self.ks.iter() {
            let (k, v) = guard.into_inner().map_err(fjall_err)?;
            let Ok(key) = std::str::from_utf8(k.as_ref()) else {
                continue;
            };
            match decode_value(v.as_ref()) {
                Ok(unit) => units.push((key.to_string(), unit)),
                Err(error) => eprintln!(
                    "soldr-daemon: unit memory history: skipping undecodable row {key:?}: {error}"
                ),
            }
        }
        Ok(units)
    }

    /// Load at most `limit` most recently updated units ordered newest-first.
    pub fn load_recent(&self, limit: usize) -> io::Result<Vec<(String, UnitMemory)>> {
        let mut units = self.load_all()?;
        if units.len() > limit && limit > 0 {
            units.select_nth_unstable_by(limit - 1, |a, b| b.1.updated_ms.cmp(&a.1.updated_ms));
            units.truncate(limit);
        } else if limit == 0 {
            units.clear();
        }
        units.sort_by(|a, b| {
            b.1.updated_ms
                .cmp(&a.1.updated_ms)
                .then_with(|| a.0.cmp(&b.0))
        });
        Ok(units)
    }

    /// Bound stored entries to at most `max_rows`, deleting the oldest rows
    /// (plus any undecodable rows) and flushing with `PersistMode::Buffer`.
    pub fn prune_to_cap(&self, max_rows: u64) -> io::Result<u64> {
        let mut valid: Vec<(i64, Vec<u8>)> = Vec::new();
        let mut corrupt: Vec<Vec<u8>> = Vec::new();
        for guard in self.ks.iter() {
            let (k, v) = guard.into_inner().map_err(fjall_err)?;
            match decode_value(v.as_ref()) {
                Ok(unit) => valid.push((unit.updated_ms, k.to_vec())),
                Err(_) => corrupt.push(k.to_vec()),
            }
        }
        let mut removed = 0_u64;
        for key in corrupt {
            self.ks.remove(key).map_err(fjall_err)?;
            removed = removed.saturating_add(1);
        }
        let cap = usize::try_from(max_rows).unwrap_or(usize::MAX);
        if valid.len() > cap {
            let excess = valid.len() - cap;
            valid.select_nth_unstable_by(excess - 1, |a, b| {
                a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1))
            });
            for (_, key) in valid.into_iter().take(excess) {
                self.ks.remove(key).map_err(fjall_err)?;
                removed = removed.saturating_add(1);
            }
        }
        if removed > 0 {
            self.persist_buffer()?;
        }
        Ok(removed)
    }

    /// Total number of raw entries currently stored in `unit_memory_v1`.
    pub fn count(&self) -> io::Result<usize> {
        let mut total = 0_usize;
        for guard in self.ks.iter() {
            let _ = guard.into_inner().map_err(fjall_err)?;
            total += 1;
        }
        Ok(total)
    }

    #[cfg(test)]
    pub(crate) fn raw_get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self
            .ks
            .get(key.as_bytes())
            .map_err(fjall_err)?
            .map(|slice| slice.to_vec()))
    }

    #[cfg(test)]
    pub(crate) fn raw_put(&self, key: &str, value: &[u8]) -> io::Result<()> {
        self.ks.insert(key.as_bytes(), value).map_err(fjall_err)?;
        self.persist_buffer()
    }
}

fn ensure_process_cwd_valid(context_path: &Path) -> io::Result<()> {
    std::env::current_dir().map(|_| ()).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "unit-memory fjall store cannot open {}: process current working directory is unavailable ({err})",
                context_path.display()
            ),
        )
    })
}

fn validate_existing_fjall_dir(dir: &Path) -> io::Result<()> {
    if !dir.join("version").try_exists()? {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jnl"))
            && !entry.file_type()?.is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "fjall journal entry {} is not a regular file",
                    entry.path().display()
                ),
            ));
        }
    }
    let keyspaces_dir = dir.join("keyspaces");
    if !keyspaces_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "fjall keyspaces directory missing at {}",
                keyspaces_dir.display()
            ),
        ));
    }
    if !keyspaces_dir.join("0").join("current").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "fjall meta keyspace marker missing at {}",
                keyspaces_dir.join("0").join("current").display()
            ),
        ));
    }
    for entry in std::fs::read_dir(&keyspaces_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let valid_id = name.to_str().and_then(|s| s.parse::<u64>().ok()).is_some();
        if !valid_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid non-numeric fjall keyspace entry {}",
                    entry.path().display()
                ),
            ));
        }
        let current_marker = entry.path().join("current");
        if current_marker.try_exists()? && !current_marker.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "fjall keyspace current marker is not a regular file: {}",
                    current_marker.display()
                ),
            ));
        }
        let tables_dir = entry.path().join("tables");
        if tables_dir.is_dir() {
            for table in std::fs::read_dir(&tables_dir)? {
                let table = table?;
                if !table.file_type()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unexpected non-file entry inside fjall tables folder {}",
                            table.path().display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn fjall_err(err: fjall::Error) -> io::Error {
    io::Error::other(format!("unit-memory fjall store error: {err}"))
}
