//! Opens the daemon's state databases during startup without holding it up.

use crate::cache_lib::cook_index;
use crate::cache_lib::state_store::{BuildsDomain, DbPath, EventsDomain};
use crate::core::NormalizedPath;
use crate::daemon::bringup::{phase, BringupRecorder};
use crate::daemon::db;

/// Create and migrate the state databases on a blocking thread.
///
/// Nobody may wait for this (soldr#6053). The broker probes the SESSION
/// endpoint as soon as the route claim exists, and gives up on the daemon if
/// nothing answers. On a busy disk these opens took 37 s. Whoever needs a
/// database opens it itself, with the same setup and its own busy budget, so a
/// slow or failed open here costs bookkeeping and not the build (soldr#3950).
/// No open takes `PRAGMA locking_mode=EXCLUSIVE`: daemon and commands share
/// these files through WAL.
pub(crate) fn prepare_in_background(
    builds: DbPath<BuildsDomain>,
    events: DbPath<EventsDomain>,
    cook: NormalizedPath,
    mut bringup: BringupRecorder,
) {
    drop(kernal_api::rt::tokio::task::spawn_blocking(move || {
        init_non_fatal("builds.sqlite3", || db::ensure_builds_initialized(&builds));
        init_non_fatal("events.sqlite3", || db::ensure_events_initialized(&events));
        init_non_fatal("cook.sqlite3", || {
            cook_index::ensure_initialized(cook.as_path())
        });
        bringup.phase(phase::STATE_STORE);

        // soldr#4354: index legacy `daemon_events` rows once, after the schema
        // exists, so per-build reads stop decoding the whole table.
        match db::backfill_event_sessions(&events) {
            Ok(0) => {}
            Ok(rows) => {
                kernal_api::log::tracing::info!(
                    rows,
                    "indexed legacy daemon_events rows by session"
                )
            }
            Err(error) => {
                kernal_api::log::tracing::warn!(%error, "daemon_events session backfill failed")
            }
        }
    }));
}

fn init_non_fatal<E: std::fmt::Display>(label: &str, init: impl FnOnce() -> Result<(), E>) {
    let started = std::time::Instant::now();
    if let Err(error) = init() {
        kernal_api::log::tracing::warn!(
            db = label,
            elapsed_ms = started.elapsed().as_millis() as u64,
            busy_budget_ms =
                crate::cache_lib::state_store::REQUIRED_BUSY_TIMEOUT.as_millis() as u64,
            error = %error,
            "non-fatal daemon startup state DB initialization deferred (soldr#3950)"
        );
    }
}
