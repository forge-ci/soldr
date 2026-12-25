//! Root ownership taken by a process that is not the daemon (soldr#5310).
//!
//! `root-owner.lock` is still the only thing that excludes a second writer.
//! Two companion locks say who is on either side of it, so neither mistakes
//! the other: `root-offline.lock` is held by a command-line process for as
//! long as it owns the root, and `root-waiting.lock` by a daemon waiting for
//! the root. A starting daemon waits for an offline holder instead of exiting
//! (each exit costs one of the broker's three spawn attempts per 30 s), and
//! no further command takes the root while a daemon is waiting.
//!
//! Offline holds must stay short: do filesystem walks and deletions without
//! the guard.

use super::root_ownership::RootOwnershipGuard;
use crate::core::SoldrPaths;
use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use std::fs::OpenOptions;
use std::path::PathBuf;

const OFFLINE_HOLDER_LOCK_NAME: &str = "root-offline.lock";
const DAEMON_WAITING_LOCK_NAME: &str = "root-waiting.lock";

/// Command-line ownership of a root for one short offline write. Field order
/// matters: the root is released before the marker that explains it.
pub struct OfflineRootGuard {
    owner: RootOwnershipGuard,
    _marker: OwnedFileLock,
}

impl OfflineRootGuard {
    /// `None` when the root is owned or a daemon is waiting for it.
    pub fn try_acquire(paths: &SoldrPaths) -> std::io::Result<Option<Self>> {
        if Self::daemon_is_waiting(paths) {
            return Ok(None);
        }
        let Some(marker) = take(paths, OFFLINE_HOLDER_LOCK_NAME)? else {
            return Ok(None);
        };
        Ok(RootOwnershipGuard::try_acquire(paths)?.map(|owner| Self {
            owner,
            _marker: marker,
        }))
    }

    /// Whether a starting daemon is waiting for this root.
    pub fn daemon_is_waiting(paths: &SoldrPaths) -> bool {
        is_held(paths, DAEMON_WAITING_LOCK_NAME)
    }
}

impl std::ops::Deref for OfflineRootGuard {
    type Target = RootOwnershipGuard;

    fn deref(&self) -> &RootOwnershipGuard {
        &self.owner
    }
}

/// Whether a command-line process, not a daemon, is on the root.
pub(super) fn offline_holder_present(paths: &SoldrPaths) -> bool {
    is_held(paths, OFFLINE_HOLDER_LOCK_NAME)
}

/// Held by a daemon for as long as it waits for the root. `None` when it could
/// not be taken now; the caller tries again on its next poll.
pub(super) fn announce_waiting(paths: &SoldrPaths) -> Option<OwnedFileLock> {
    take(paths, DAEMON_WAITING_LOCK_NAME).ok().flatten()
}

fn lock_path(paths: &SoldrPaths, name: &str) -> PathBuf {
    crate::cache_lib::soldr_daemon_dir(paths).join(name)
}

fn take(paths: &SoldrPaths, name: &str) -> std::io::Result<Option<OwnedFileLock>> {
    std::fs::create_dir_all(crate::cache_lib::soldr_daemon_dir(paths))?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path(paths, name))?;
    match try_lock_exclusive_owned(file) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Probe without creating anything.
fn is_held(paths: &SoldrPaths, name: &str) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path(paths, name))
    else {
        return false;
    };
    matches!(
        try_lock_exclusive_owned(file),
        Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error)
    )
}
