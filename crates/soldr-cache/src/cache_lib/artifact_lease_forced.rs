//! Removal that gets past read-only directories, and removes what it can when
//! something is truly stuck. Used only after an ordinary removal was denied,
//! under the same exclusive lease.

use super::{remove_dir_all_with_lease, try_acquire_exclusive, DeletionLeaseProof};
use crate::cache_lib::target_registry::directory_size;
use crate::core::NormalizedPath;
use std::fs;
use std::io;
use std::path::Path;

/// What [`remove_dir_all_unblocking_exclusive`] managed to remove.
#[derive(Debug)]
pub enum TreeRemoval {
    Removed,
    /// `blocked` is the first path that could not be removed.
    Partial {
        blocked: NormalizedPath,
        error: io::Error,
        freed_bytes: u64,
    },
}

type Unlock<'a> = &'a dyn Fn(&Path) -> io::Result<bool>;

/// [`super::remove_dir_all_exclusive`], except that a permission error makes
/// the tree's own directories writable by their owner and tries again.
/// `known_bytes` is the tree's size if the caller has it, else 0.
pub fn remove_dir_all_unblocking_exclusive(
    path: &Path,
    known_bytes: u64,
) -> io::Result<TreeRemoval> {
    let _ = fs::symlink_metadata(path)?;
    let Some(lease) = try_acquire_exclusive(path)? else {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("artifact lease is held for {}", path.display()),
        ));
    };
    remove_unblocking(
        path,
        known_bytes,
        &lease.deletion_proof(),
        &crate::platform::fs::permissions::make_dir_owner_writable,
    )
}

pub(super) fn remove_unblocking(
    path: &Path,
    known_bytes: u64,
    proof: &DeletionLeaseProof<'_>,
    unlock: Unlock<'_>,
) -> io::Result<TreeRemoval> {
    match remove_dir_all_with_lease(path, proof) {
        Ok(()) => return Ok(TreeRemoval::Removed),
        Err(error) if error.kind() != io::ErrorKind::PermissionDenied => return Err(error),
        Err(_) => {}
    }
    unlock_directories(path, unlock);
    let before = directory_size(path).max(known_bytes);
    let mut blocked = None;
    remove_what_can_be(path, proof, &mut blocked);
    Ok(match blocked {
        Some((blocked, error)) => TreeRemoval::Partial {
            blocked,
            error,
            freed_bytes: before.saturating_sub(directory_size(path)),
        },
        None => TreeRemoval::Removed,
    })
}

/// `file_type` does not follow links, so nothing outside `path` is touched.
fn unlock_directories(path: &Path, unlock: Unlock<'_>) {
    // A directory that cannot be unlocked is reported by the removal.
    let _ = unlock(path);
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let child = NormalizedPath::new(path).join(entry.file_name());
            unlock_directories(child.as_path(), unlock);
        }
    }
}

fn remove_what_can_be(
    path: &Path,
    proof: &DeletionLeaseProof<'_>,
    blocked: &mut Option<(NormalizedPath, io::Error)>,
) {
    if remove_dir_all_with_lease(path, proof).is_ok() {
        return;
    }
    let mut note = |path: &Path, result: io::Result<()>| match result {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            blocked.get_or_insert((NormalizedPath::new(path), error));
        }
        _ => {}
    };
    match fs::read_dir(path) {
        Ok(entries) => {
            let mut directories = Vec::new();
            for entry in entries.flatten() {
                let child = NormalizedPath::new(path).join(entry.file_name());
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    directories.push(child);
                } else {
                    // A Windows directory link needs `remove_dir`.
                    let child = child.as_path();
                    note(
                        child,
                        fs::remove_file(child)
                            .or_else(|error| fs::remove_dir(child).map_err(|_| error)),
                    );
                }
            }
            for child in directories {
                remove_what_can_be(child.as_path(), proof, blocked);
            }
        }
        Err(error) => note(path, Err(error)),
    }
    if let Err(error) = fs::remove_dir(path) {
        if error.kind() != io::ErrorKind::NotFound {
            blocked.get_or_insert((NormalizedPath::new(path), error));
        }
    }
}

#[cfg(test)]
#[path = "artifact_lease_forced_tests.rs"]
mod tests;
