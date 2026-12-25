//! Offline access to the target inventory in short steps (soldr#5310).
//!
//! A starting daemon waits for the root, so no command may keep it while
//! walking or deleting. Each access here takes the root, reads or writes
//! `targets.sqlite3`, and lets go.

use crate::cache_lib::target_inventory::{current_unix_seconds, TargetInventory};
use crate::cache_lib::target_registry::TargetRow;
use crate::core::{SoldrError, SoldrPaths};
use std::path::{Path, PathBuf};

/// Run `step` on the persisted inventory. `None` when the root is owned, a
/// daemon is waiting for it, or the database cannot be opened.
pub(super) fn with_inventory<R>(
    paths: &SoldrPaths,
    step: impl FnOnce(&TargetInventory) -> R,
) -> Option<R> {
    let owner = crate::daemon::lifecycle::OfflineRootGuard::try_acquire(paths)
        .ok()
        .flatten()?;
    let db_path = crate::cache_lib::targets_db(paths);
    let inventory =
        crate::daemon::offline_state_db::open_target_inventory(owner.state_db_proof(), &db_path)
            .ok()?;
    Some(step(&inventory))
}

/// A copy of the persisted inventory to reclaim from.
pub(super) struct Snapshot {
    pub(super) inventory: TargetInventory,
    targets: Vec<PathBuf>,
    private_roots: Vec<PathBuf>,
}

impl Snapshot {
    pub(super) fn take(paths: &SoldrPaths) -> Option<Self> {
        let mut inventory =
            with_inventory(paths, |persisted| persisted.snapshot_in_memory())?.ok()?;
        let targets = target_paths(&inventory);
        let private_roots = private_root_paths(&inventory);
        let persisted = paths.clone();
        inventory.set_recheck(move |copy, path| recheck(&persisted, copy, path));
        let persisted = paths.clone();
        inventory.set_private_root_recheck(move |copy, root| {
            recheck_private_root(&persisted, copy, root)
        });
        Some(Self {
            inventory,
            targets,
            private_roots,
        })
    }

    /// Delete from the persisted inventory what reclaiming dropped from the
    /// copy. A row left behind because the daemon has the root is pruned by a
    /// later pass, which finds its directory gone.
    pub(super) fn commit(self, paths: &SoldrPaths) {
        let targets_left = target_paths(&self.inventory);
        let roots_left = private_root_paths(&self.inventory);
        let gone: Vec<PathBuf> = self
            .targets
            .into_iter()
            .filter(|path| !targets_left.contains(path) && !path.is_dir())
            .collect();
        let gone_roots: Vec<PathBuf> = self
            .private_roots
            .into_iter()
            .filter(|root| !roots_left.contains(root) && !root.exists())
            .collect();
        if gone.is_empty() && gone_roots.is_empty() {
            return;
        }
        let written = with_inventory(paths, |persisted| {
            let _ = persisted.remove_entries(&gone);
            for root in &gone_roots {
                let _ = persisted.remove_private_root(root);
            }
        });
        if written.is_none() && !gone.is_empty() {
            let _ = super::daemon_remove_registry_rows(paths, gone);
        }
    }
}

/// A build may have used `path` since the copy was taken. When that cannot be
/// checked, the copy says it was just built, which keeps the directory.
fn recheck(paths: &SoldrPaths, copy: &TargetInventory, path: &Path) {
    let latest = with_inventory(paths, |persisted| persisted.get(path));
    let last_build_unix = match latest {
        Some(Ok(Some(entry))) => entry.last_build_unix,
        Some(Ok(None)) => return,
        Some(Err(_)) | None => current_unix_seconds().unwrap_or(i64::MAX),
    };
    record_reread(copy, path, last_build_unix);
}

/// The same re-read for a copy of the registry a daemon owns.
pub(super) fn follow_registry(
    copy: &mut TargetInventory,
    registry: impl Fn() -> Result<Vec<TargetRow>, SoldrError> + Send + 'static,
) {
    copy.set_recheck(move |copy, path| {
        use crate::cache_lib::target_inventory::normalize_path_key;
        let key = normalize_path_key(path);
        let last_build_unix = match registry() {
            Ok(rows) => match rows
                .into_iter()
                .find(|row| normalize_path_key(&row.path) == key)
            {
                Some(row) => row.last_used,
                None => return,
            },
            Err(_) => current_unix_seconds().unwrap_or(i64::MAX),
        };
        record_reread(copy, path, last_build_unix);
    });
}

fn record_reread(copy: &TargetInventory, path: &Path, last_build_unix: i64) {
    let _ = copy.record_build(
        path,
        &crate::cache_lib::target_inventory::volume_key_or_empty(path),
        last_build_unix,
        0,
        crate::cache_lib::gc::in_linked_git_worktree(path),
    );
}

/// [`recheck`] for a private `SOLDR_CACHE_DIR` root.
fn recheck_private_root(paths: &SoldrPaths, copy: &TargetInventory, root: &Path) {
    let latest = with_inventory(paths, |persisted| {
        // A build that found the database busy left its use in the inbox.
        persisted.drain_private_root_inbox(&paths.root);
        persisted.private_root_last_used(root)
    });
    let last_used = match latest {
        Some(Ok(Some(last_used))) => last_used,
        Some(Ok(None)) => return,
        Some(Err(_)) | None => current_unix_seconds().unwrap_or(i64::MAX),
    };
    let _ = copy.record_private_root(root, last_used, 0);
}

fn target_paths(inventory: &TargetInventory) -> Vec<PathBuf> {
    let entries = inventory.list().unwrap_or_default();
    entries.into_iter().map(|entry| entry.path).collect()
}

fn private_root_paths(inventory: &TargetInventory) -> Vec<PathBuf> {
    let roots = inventory.list_private_roots().unwrap_or_default();
    roots.into_iter().map(|root| root.root_path).collect()
}

#[cfg(test)]
#[path = "offline_inventory_tests.rs"]
mod tests;
