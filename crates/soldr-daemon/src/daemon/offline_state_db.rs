//! Capability-gated offline state-DB operations for CLI fallback paths
//! (soldr#5130).
//!
//! The daemon is the production owner of the split SQLite state stores. A CLI
//! command may touch those databases directly only when no daemon owns the
//! root — proven statically by presenting a [`StateDbOwnerProof`] obtained
//! from a live [`RootOwnershipGuard`].
//!
//! Calling any offline opener without a live `&RootOwnershipGuard` fails to
//! compile:
//!
//! Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
//!
//! ```compile_fail
//! use soldr_cache::cache_lib::state_store::{BuildsDomain, DbPath};
//! use soldr_daemon::daemon::offline_state_db::get_build;
//!
//! fn forged_proof(path: &DbPath<BuildsDomain>) {
//!     let _ = get_build((), path, 1);
//! }
//! ```
//!
//! ```compile_fail
//! use soldr_daemon::daemon::offline_state_db::StateDbOwnerProof;
//!
//! fn cannot_construct_proof_directly() -> StateDbOwnerProof<'static> {
//!     StateDbOwnerProof { _guard: todo!() }
//! }
//! ```

use std::ops::Deref;

use crate::cache_lib::cook_gc::{self, CookEvictReport};
use crate::cache_lib::state_store::{BuildsDomain, DbPath, EventsDomain, TargetsDomain};
use crate::cache_lib::target_inventory::{InventoryError, TargetInventory};
use crate::cache_lib::target_registry::{RegistryError, TargetRegistry};
use crate::core::{CookConfig, SoldrPaths};
use crate::daemon::db;
use crate::daemon::history_gc::{self, HistoryGcOptions, HistoryGcReport};
use crate::daemon::lifecycle::{OfflineRootGuard, RootOwnershipGuard};
use crate::daemon::protocol::BuildRecord;

/// Unforgeable proof that the caller holds a live [`RootOwnershipGuard`]
/// excluding any daemon from owning the target `SOLDR_CACHE_DIR` (soldr#5130).
#[derive(Clone, Copy)]
pub struct StateDbOwnerProof<'a> {
    _guard: &'a RootOwnershipGuard,
}

impl RootOwnershipGuard {
    /// Mint a [`StateDbOwnerProof`] tied to the lifetime of this live
    /// root-ownership lock guard.
    pub fn state_db_proof(&self) -> StateDbOwnerProof<'_> {
        StateDbOwnerProof { _guard: self }
    }
}

/// Lifetime-bound [`TargetRegistry`] handle tied to a live
/// [`StateDbOwnerProof`] (and therefore [`RootOwnershipGuard`]), so the
/// handle cannot outlive the root-ownership lock at compile time (soldr#5130):
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// use soldr_cache::cache_lib::state_store::{DbPath, TargetsDomain};
/// use soldr_daemon::daemon::lifecycle::RootOwnershipGuard;
/// use soldr_daemon::daemon::offline_state_db::open_target_registry;
///
/// fn cannot_outlive_guard(guard: RootOwnershipGuard, path: &DbPath<TargetsDomain>) {
///     let reg = open_target_registry(guard.state_db_proof(), path).unwrap();
///     drop(guard);
///     let _ = reg.list();
/// }
/// ```
pub struct OfflineTargetRegistry<'a> {
    inner: TargetRegistry,
    _proof: StateDbOwnerProof<'a>,
}

impl Deref for OfflineTargetRegistry<'_> {
    type Target = TargetRegistry;

    fn deref(&self) -> &TargetRegistry {
        &self.inner
    }
}

/// Lifetime-bound [`TargetInventory`] handle tied to a live
/// [`StateDbOwnerProof`] (and therefore [`RootOwnershipGuard`]), preventing
/// use after the root-ownership lock is released (soldr#5130).
pub struct OfflineTargetInventory<'a> {
    inner: TargetInventory,
    _proof: StateDbOwnerProof<'a>,
}

impl Deref for OfflineTargetInventory<'_> {
    type Target = TargetInventory;

    fn deref(&self) -> &TargetInventory {
        &self.inner
    }
}

/// Open `targets.sqlite3` as a lifetime-bound [`OfflineTargetRegistry`] while
/// holding root ownership.
pub fn open_target_registry<'a>(
    proof: StateDbOwnerProof<'a>,
    db_path: &DbPath<TargetsDomain>,
) -> Result<OfflineTargetRegistry<'a>, RegistryError> {
    Ok(OfflineTargetRegistry {
        inner: TargetRegistry::open(db_path.as_path())?,
        _proof: proof,
    })
}

/// Open `targets.sqlite3` as a lifetime-bound [`OfflineTargetInventory`] while
/// holding root ownership.
pub fn open_target_inventory<'a>(
    proof: StateDbOwnerProof<'a>,
    db_path: &DbPath<TargetsDomain>,
) -> Result<OfflineTargetInventory<'a>, InventoryError> {
    Ok(OfflineTargetInventory {
        inner: TargetInventory::open(db_path.as_path())?,
        _proof: proof,
    })
}

/// Read one build record from `builds.sqlite3` while holding root ownership.
pub fn get_build(
    _proof: StateDbOwnerProof<'_>,
    db_path: &DbPath<BuildsDomain>,
    session_id: u64,
) -> Result<Option<BuildRecord>, RegistryError> {
    db::get_build(db_path, session_id)
}

/// Insert or update one build record in `builds.sqlite3` while holding root ownership.
pub fn upsert_build(
    _proof: StateDbOwnerProof<'_>,
    db_path: &DbPath<BuildsDomain>,
    record: &BuildRecord,
) -> Result<(), RegistryError> {
    db::upsert_build(db_path, record)
}

/// Aggregate session compile events from `events.sqlite3` while holding root ownership.
pub fn aggregate_session(
    _proof: StateDbOwnerProof<'_>,
    db_path: &DbPath<EventsDomain>,
    session_id: u64,
) -> Result<(u32, Option<u64>, Option<String>), RegistryError> {
    db::aggregate_session(db_path, session_id)
}

/// Prune expired rows from `events.sqlite3` while holding root ownership.
pub fn prune_events_older_than(
    _proof: StateDbOwnerProof<'_>,
    paths: &SoldrPaths,
    db_path: &DbPath<EventsDomain>,
    cutoff_ms: i64,
) -> Result<u64, RegistryError> {
    let give_way = || OfflineRootGuard::daemon_is_waiting(paths);
    let db = db::open_events_handle(db_path)?;
    let mut removed = 0_u64;
    loop {
        let report = crate::daemon::db_prune::prune_events_chunk_in(
            &db,
            cutoff_ms,
            Some(crate::cache_lib::gc_policy::DAEMON_EVENTS_MAX_ROWS),
            &crate::daemon::db_prune::PruneBudget::events_default(),
            &give_way,
        )?;
        removed = removed.saturating_add(report.removed);
        crate::daemon::test_point::reached("event_chunk");
        if !report.has_more || report.removed == 0 || give_way() {
            return Ok(removed);
        }
    }
}

/// Run an offline cook-cache eviction pass while holding root ownership.
pub fn cook_evict_pass(
    _proof: StateDbOwnerProof<'_>,
    paths: &SoldrPaths,
    config: &CookConfig,
) -> CookEvictReport {
    cook_gc::cook_evict_pass_yielding(paths, config, None, &|| {
        OfflineRootGuard::daemon_is_waiting(paths)
    })
}

/// Hold the history root to its size cap from a command (soldr#5310). `None`
/// when the root is not free. The archives are sized before the root is taken.
pub fn enforce_history_cap(
    paths: &SoldrPaths,
    db_path: &DbPath<BuildsDomain>,
    options: &HistoryGcOptions,
) -> Option<history_gc::HistoryGcReport> {
    let sizes = history_gc::measure_archives(paths);
    let _owner = OfflineRootGuard::try_acquire(paths).ok().flatten()?;
    let give_way = || OfflineRootGuard::daemon_is_waiting(paths);
    Some(history_gc::sweep_presized(
        paths, db_path, options, &sizes, &give_way,
    ))
}

/// Sweep build-history archives against `builds.sqlite3` while holding root ownership.
pub fn history_gc_sweep(
    _proof: StateDbOwnerProof<'_>,
    paths: &SoldrPaths,
    db_path: &DbPath<BuildsDomain>,
    options: &HistoryGcOptions,
) -> HistoryGcReport {
    history_gc::sweep_yielding(paths, db_path, options, &|| {
        OfflineRootGuard::daemon_is_waiting(paths)
    })
}

#[cfg(test)]
#[path = "offline_state_db_tests.rs"]
mod tests;
