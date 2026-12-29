//! Windows volume identity, topology, and free-space probes.

use crate::platform::fs::volume::{DeviceId, FsTopology, SpacePoolId, VolumeKind};
use std::io;
use std::path::Path;

fn drive_letter(path: &Path) -> Option<String> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = canonical.to_string_lossy().to_string();
    // Strip UNC prefix \\?\ if present.
    let trimmed = s.trim_start_matches(r"\\?\");
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Some((bytes[0] as char).to_ascii_uppercase().to_string());
    }
    None
}

/// Synthetic device id derived from drive letter on Windows.
pub fn device_id(path: &Path) -> Option<DeviceId> {
    let label = drive_letter(path)?;
    let byte = label.as_bytes().first().copied()?;
    Some(DeviceId::new(u64::from(byte)))
}

/// Shared physical space-pool identity for `path` on Windows.
pub fn space_pool_id(path: &Path) -> Option<SpacePoolId> {
    drive_letter(path).map(SpacePoolId::VolumeLabel)
}

/// Volume identity for `path`: the uppercase drive letter (`C`, `D`), or
/// `None` when no drive letter can be derived.
pub fn identity(path: &Path) -> Option<String> {
    space_pool_id(path).map(|pool| pool.to_volume_key())
}

/// Filesystem topology for `path` on Windows.
pub fn topology(path: &Path) -> FsTopology {
    match (space_pool_id(path), device_id(path)) {
        (Some(pool), Some(dev)) => FsTopology::NonCheckpointing {
            magic: 0,
            pool,
            dev,
        },
        _ => FsTopology::Unknown,
    }
}

/// Btrfs subvolumes only exist on Linux.
pub fn is_btrfs_subvolume(_path: &Path) -> bool {
    false
}

/// Btrfs subvolumes only exist on Linux.
pub fn delete_btrfs_subvolume_sync(path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "btrfs subvolumes are not supported on Windows: {}",
            path.display()
        ),
    ))
}

/// Free space on the volume containing `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    kernal_api::platform::resources::available_space(path)
}

/// Classify the filesystem holding `path` (soldr#5193). Only Linux has the
/// overlayfs copy-up hazard; a read-only volume here fails `link` with an
/// error the caller already counts as skipped.
pub fn kind(_path: &Path) -> VolumeKind {
    VolumeKind::Writable
}

/// Whether files written below `path` may live in memory (soldr#5373). Only
/// Linux runners put build folders on tmpfs.
pub fn may_use_memory(_path: &Path) -> bool {
    false
}
