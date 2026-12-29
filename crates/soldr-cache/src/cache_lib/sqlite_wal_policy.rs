//! Bounded WAL policy and pragma enforcement helpers for [`super`].

use rusqlite::Connection;
use std::num::{NonZeroU32, NonZeroU64};

/// Bounded non-blocking PASSIVE auto-checkpoint threshold in WAL pages
/// (~8 MiB at SQLite's 4 KiB default page size, soldr#5768 T6-1, soldr#5833).
pub const WAL_AUTOCHECKPOINT_PAGES: u32 = 2_000;

/// Upper bound on SQLite `-wal` file size retained after reset/truncation
/// (16 MiB, soldr#5768 T6-2, soldr#5833).
pub const WAL_JOURNAL_SIZE_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// Durability policy for a bounded WAL SQLite connection (soldr#5833, Adv-6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalDurability {
    /// Safe WAL durability (`PRAGMA synchronous=NORMAL`). Required for
    /// lease/catalog databases and whenever `DurabilityMode::Strict` is active.
    Normal,
    /// Disposable telemetry-only fast path (`PRAGMA synchronous=OFF` when
    /// `DurabilityMode::current() != DurabilityMode::Strict`; automatically
    /// promoted to `NORMAL` under `DurabilityMode::Strict`).
    DisposableAsync,
}

/// Typed WAL pragma contract enforced by [`super::WalBoundedConn`] and
/// centralized openers (soldr#5833, ST-16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalPolicy {
    pub durability: WalDurability,
    pub autocheckpoint_pages: NonZeroU32,
    pub journal_size_limit_bytes: NonZeroU64,
    pub mmap_size_bytes: Option<i64>,
}

impl WalPolicy {
    /// Default durable WAL policy (`synchronous=NORMAL`, `wal_autocheckpoint=2000`,
    /// `journal_size_limit=16 MiB`, `NO_CKPT_ON_CLOSE=true`).
    #[must_use]
    pub const fn durable_default() -> Self {
        Self {
            durability: WalDurability::Normal,
            autocheckpoint_pages: NonZeroU32::new(WAL_AUTOCHECKPOINT_PAGES).unwrap(),
            journal_size_limit_bytes: NonZeroU64::new(WAL_JOURNAL_SIZE_LIMIT_BYTES).unwrap(),
            mmap_size_bytes: None,
        }
    }

    /// Disposable telemetry WAL policy (`synchronous=OFF` unless
    /// `DurabilityMode::Strict`, `wal_autocheckpoint=2000`,
    /// `journal_size_limit=16 MiB`, `NO_CKPT_ON_CLOSE=true`).
    #[must_use]
    pub const fn disposable_telemetry(mmap_size_bytes: Option<i64>) -> Self {
        Self {
            durability: WalDurability::DisposableAsync,
            autocheckpoint_pages: NonZeroU32::new(WAL_AUTOCHECKPOINT_PAGES).unwrap(),
            journal_size_limit_bytes: NonZeroU64::new(WAL_JOURNAL_SIZE_LIMIT_BYTES).unwrap(),
            mmap_size_bytes,
        }
    }

    /// Effective `PRAGMA synchronous` value for the current process durability
    /// mode: never returns `OFF` under `DurabilityMode::Strict` or
    /// [`WalDurability::Normal`].
    #[must_use]
    pub fn effective_synchronous_pragma(self) -> &'static str {
        use soldr_platform::durability::DurabilityMode;
        match self.durability {
            WalDurability::Normal => "NORMAL",
            WalDurability::DisposableAsync => {
                if DurabilityMode::current() == DurabilityMode::Strict {
                    "NORMAL"
                } else {
                    "OFF"
                }
            }
        }
    }
}

/// Apply bounded WAL connection-local pragmas and `NO_CKPT_ON_CLOSE` (including
/// under `DurabilityMode::Strict`, soldr#5833 Adv-6.2 / Adv-6.5).
pub fn apply_wal_bounds(conn: &Connection, policy: WalPolicy) -> rusqlite::Result<()> {
    let sync = policy.effective_synchronous_pragma();
    let autockpt = policy.autocheckpoint_pages.get();
    let journal_limit = policy.journal_size_limit_bytes.get();
    conn.execute_batch(&format!(
        "PRAGMA synchronous={sync}; \
         PRAGMA wal_autocheckpoint={autockpt}; \
         PRAGMA journal_size_limit={journal_limit};"
    ))?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    if let Some(mmap_bytes) = policy.mmap_size_bytes {
        let _ = conn.execute_batch(&format!("PRAGMA mmap_size={mmap_bytes};"));
    }
    Ok(())
}
