//! macOS volume identity, topology, and free-space probes.

use crate::platform::fs::volume::{DeviceId, FsTopology, SpacePoolId, VolumeKind};
use std::io;
use std::path::{Path, PathBuf};

fn nearest_existing_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    abs.ancestors()
        .find(|candidate| candidate.exists())
        .map(|existing| std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf()))
}

/// Raw OS device id (`st_dev`) for `path`.
pub fn device_id(path: &Path) -> Option<DeviceId> {
    use std::os::unix::fs::MetadataExt;
    let existing = nearest_existing_path(path)?;
    let meta = std::fs::metadata(&existing).ok()?;
    Some(DeviceId::new(meta.dev()))
}

/// Shared physical space-pool identity for `path` on macOS.
pub fn space_pool_id(path: &Path) -> Option<SpacePoolId> {
    device_id(path).map(SpacePoolId::Device)
}

/// Volume identity for `path`: the device id from `stat()`.
pub fn identity(path: &Path) -> Option<String> {
    space_pool_id(path).map(|pool| pool.to_volume_key())
}

/// Filesystem topology for `path` on macOS.
pub fn topology(path: &Path) -> FsTopology {
    match device_id(path) {
        Some(dev) => FsTopology::NonCheckpointing {
            magic: 0,
            pool: SpacePoolId::Device(dev),
            dev,
        },
        None => FsTopology::Unknown,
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
            "btrfs subvolumes are not supported on macOS: {}",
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
