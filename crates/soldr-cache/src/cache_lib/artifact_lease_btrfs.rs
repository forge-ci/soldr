//! Topology-aware directory removal dispatch for [`super`] (ADV1-12, soldr#5828).

use std::fs;
use std::io;
use std::path::Path;

pub(super) fn is_readonly_fs_error(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::ReadOnlyFilesystem
}

/// Remove `path` using the supplied plain-directory and btrfs-subvolume
/// deleters, dispatching confirmed btrfs subvolumes (and `EROFS` fallbacks
/// on btrfs) to the subvolume deleter so read-only btrfs snapshots never loop
/// `EROFS` forever in `reap_pending` (ADV1-12, soldr#5828).
pub(super) fn remove_dir_topology_aware<P, B, I>(
    path: &Path,
    is_subvol: I,
    mut remove_plain: P,
    mut delete_btrfs_subvol: B,
) -> io::Result<()>
where
    I: Fn(&Path) -> bool,
    P: FnMut(&Path) -> io::Result<()>,
    B: FnMut(&Path) -> io::Result<()>,
{
    if is_subvol(path) {
        return delete_btrfs_subvol(path);
    }
    match remove_plain(path) {
        Ok(()) => Ok(()),
        Err(err)
            if (is_readonly_fs_error(&err) || err.kind() == io::ErrorKind::PermissionDenied)
                && is_subvol(path) =>
        {
            delete_btrfs_subvol(path)
        }
        Err(err) if is_readonly_fs_error(&err) => {
            // A plain directory on btrfs may contain nested read-only
            // subvolumes (e.g. a worktree or snapshot root) that cause
            // `remove_dir_all` to fail with EROFS. Clear and delete any
            // nested subvolumes bottom-up, then retry plain removal once.
            if clear_nested_btrfs_subvolumes(path, &is_subvol, &mut delete_btrfs_subvol)? > 0 {
                remove_plain(path)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn clear_nested_btrfs_subvolumes<I, B>(
    root: &Path,
    is_subvol: &I,
    delete_btrfs_subvol: &mut B,
) -> io::Result<usize>
where
    I: Fn(&Path) -> bool,
    B: FnMut(&Path) -> io::Result<()>,
{
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(0);
    };
    let normalized_root = crate::core::NormalizedPath::new(root);
    let mut deleted = 0usize;
    for entry in entries.flatten() {
        let child = normalized_root.join(entry.file_name());
        let child = child.as_path();
        let Ok(meta) = fs::symlink_metadata(child) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if is_subvol(child) {
            delete_btrfs_subvol(child)?;
            deleted += 1;
        } else {
            deleted += clear_nested_btrfs_subvolumes(child, is_subvol, delete_btrfs_subvol)?;
        }
    }
    Ok(deleted)
}
