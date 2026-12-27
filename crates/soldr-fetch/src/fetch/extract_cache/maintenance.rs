//! Inventory and reclamation of verified extraction entries.

use super::{invalid, is_digest, lock_path, open_lock, read_valid_stamp, Profile};
use crate::core::SoldrError;
use crate::fetch::proxy::quota;
use crate::fetch::proxy::store::{evict_lru, Blob, GcReport};
use crate::platform::fs::links;
use crate::platform::host::facts::{os, HostOs};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Keep this lease alive for the full lifetime of a direct reader or mount.
pub struct TreeLease {
    path: PathBuf,
    _lock: File,
}

impl TreeLease {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TreeLease {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self._lock);
    }
}

/// Pin a published tree by key, including when the cache is mounted read-only.
/// A caller using this as a mount lower must keep the lease until unmount.
pub fn lease_tree(root: &Path, key: &str) -> Result<TreeLease, SoldrError> {
    lease_tree_with(root, key, None, |file| {
        crate::platform::wait::lock_shared_for(file, crate::platform::wait::LONG_LOCK)
    })
}

/// A busy entry is a miss for read-through consumers with a private fallback.
pub(super) fn try_lease_tree(
    root: &Path,
    key: &str,
    profile: Option<&Profile>,
) -> Result<TreeLease, SoldrError> {
    lease_tree_with(root, key, profile, kernal_api::fs_try_lock_shared)
}

fn lease_tree_with(
    root: &Path,
    key: &str,
    profile: Option<&Profile>,
    lock_shared: impl FnOnce(&File) -> io::Result<()>,
) -> Result<TreeLease, SoldrError> {
    if !is_digest(key) {
        return Err(invalid("invalid extracted-tree key").into());
    }
    let lock = File::open(lock_path(root, key))?;
    lock_shared(&lock)?;
    let entry = root.join("v1").join(key);
    let lease = TreeLease {
        path: entry.join("tree"),
        _lock: lock,
    };
    read_valid_stamp(&entry, key, profile, profile.is_some())?;
    Ok(lease)
}

#[derive(serde::Deserialize)]
struct InventoryStamp {
    #[serde(flatten)]
    profile: Profile,
    last_access: u64,
    bytes: u64,
}

fn inventory_entry(path: PathBuf, key: String) -> Option<Blob> {
    for (path, dir) in [
        (&path, true),
        (&path.join("tree"), true),
        (&path.join("stamp.json"), false),
    ] {
        let metadata = fs::symlink_metadata(path).ok()?;
        if links::is_link_or_reparse(&metadata)
            || if dir {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return None;
        }
    }
    let stamp: InventoryStamp =
        serde_json::from_reader(File::open(path.join("stamp.json")).ok()?).ok()?;
    if stamp.profile.key() != key {
        return None;
    }
    Some(Blob {
        path,
        name: key,
        bytes: stamp.bytes,
        used: UNIX_EPOCH.checked_add(Duration::from_secs(stamp.last_access))?,
    })
}

fn paths(root: &Path) -> impl Iterator<Item = (PathBuf, String)> {
    fs::read_dir(root.join("v1"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let key = entry.file_name().into_string().ok()?;
            is_digest(&key).then(|| (entry.path(), key))
        })
}

/// Entry count and logical payload bytes, as recorded in complete v1 stamps.
pub fn stats(root: &Path) -> (usize, u64) {
    paths(root)
        .filter_map(|(path, key)| inventory_entry(path, key))
        .fold((0, 0u64), |(count, bytes), entry| {
            (count + 1, bytes.saturating_add(entry.bytes))
        })
}

/// Reclaim abandoned data and evict the oldest unlocked trees over budget.
pub fn gc(root: &Path, max_bytes: u64) -> io::Result<GcReport> {
    if !root.join("v1").is_dir() {
        return Ok(GcReport::default());
    }
    super::prepare(root)?;
    clean_staging(root)?;
    let mut entries = Vec::new();
    for (path, key) in paths(root) {
        if let Some(entry) = inventory_entry(path.clone(), key.clone()) {
            entries.push(entry);
        } else if let Some(_lock) = quota::try_exclusive_file(open_lock(&lock_path(root, &key))?)? {
            if inventory_entry(path.clone(), key).is_none() {
                remove_entry(&path)?;
            }
        }
    }
    quota::warn_overage(
        "trees",
        entries.iter().map(|entry| entry.bytes).sum(),
        max_bytes,
    );
    evict_lru(entries, max_bytes, |entry| {
        let Some(_lock) = quota::try_exclusive_file(open_lock(&lock_path(root, &entry.name))?)?
        else {
            return Ok(false);
        };
        // A reader or publisher may have refreshed or replaced it since the scan.
        if inventory_entry(entry.path.clone(), entry.name.clone())
            .is_none_or(|current| current.used != entry.used || current.bytes != entry.bytes)
        {
            return Ok(false);
        }
        remove_entry(&entry.path)?;
        Ok(true)
    })
}

fn clean_staging(root: &Path) -> io::Result<()> {
    let Some(_lock) = quota::try_exclusive(root)? else {
        return Ok(());
    };
    // Leave recently created staging from older publishers alone.
    let cutoff = SystemTime::now() - Duration::from_secs(3600);
    for entry in fs::read_dir(root.join("tmp"))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("tree-") || name.starts_with("quarantine-"))
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|time| time < cutoff)
        {
            remove_entry(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_entry(path: &Path) -> io::Result<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if links::is_link_or_reparse(&metadata) => links::remove_if_exists(path),
        Ok(metadata) if metadata.is_dir() => {
            if os() == HostOs::Windows {
                if let Err(error) = clear_readonly(path) {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(error);
                    }
                }
            }
            fs::remove_dir_all(path)
        }
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn clear_readonly(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for child in entries {
        let child = match child {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let metadata = match child.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if links::is_link_or_reparse(&metadata) {
            continue;
        }
        if metadata.is_dir() {
            clear_readonly(&child.path())?;
        } else if metadata.is_file() && metadata.permissions().readonly() {
            match clear_readonly_file(&child.path(), metadata.permissions()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::permissions_set_readonly_false,
    reason = "called only on Windows where set_readonly(false) clears FILE_ATTRIBUTE_READONLY"
)]
pub(super) fn clear_readonly_file(path: &Path, mut mode: fs::Permissions) -> io::Result<()> {
    mode.set_readonly(false);
    fs::set_permissions(path, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// RED -> GREEN for soldr#4694 (#4686 TOCTOU twin in `remove_entry`):
    /// concurrent cleaners racing to remove the same symlink, regular file, or
    /// directory tree must never fail with `NotFound`.
    #[test]
    fn remove_entry_is_idempotent_under_concurrent_callers() {
        const ROUNDS: usize = 8;
        const THREADS: usize = 8;

        for round in 0..ROUNDS {
            let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let target = tmp.path().join("target.txt");
            fs::write(&target, b"data").unwrap();
            let symlink_path = tmp.path().join("stale-link");
            links::create("target.txt", &symlink_path, false).unwrap();
            let file_path = tmp.path().join("stale-file");
            fs::write(&file_path, b"stale").unwrap();
            let dir_path = tmp.path().join("stale-dir");
            fs::create_dir_all(dir_path.join("nested")).unwrap();
            fs::write(dir_path.join("nested/item"), b"x").unwrap();

            for path in [&symlink_path, &file_path, &dir_path] {
                let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
                let mut handles = Vec::with_capacity(THREADS);
                for thread_idx in 0..THREADS {
                    let path = path.clone();
                    let barrier = Arc::clone(&barrier);
                    handles.push(std::thread::spawn(move || {
                        barrier
                            .wait_for(crate::platform::wait::HELPER_JOIN)
                            .expect("barrier wait");
                        remove_entry(&path).map_err(|error| (round, thread_idx, path, error))
                    }));
                }
                for handle in handles {
                    if let Err((round, thread_idx, path, error)) =
                        crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                            .expect("cleaner thread must join within budget")
                    {
                        panic!(
                            "concurrent remove_entry failed \
                             (round {round}, thread {thread_idx}, path {}): {error}",
                            path.display()
                        );
                    }
                }
                assert!(fs::symlink_metadata(path).is_err());
            }
            // Already-absent path remains a clean no-op.
            remove_entry(&symlink_path).unwrap();
        }
    }
}
