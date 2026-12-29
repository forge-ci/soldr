//! Volume identity, filesystem topology, and free-space probes.

use std::fmt;

pub use crate::platform_imp::fs::volume::{
    delete_btrfs_subvolume_sync, device_id, free_bytes, identity, is_btrfs_subvolume, kind,
    may_use_memory, space_pool_id, topology,
};

/// Raw OS device identifier (`st_dev` on Unix).
///
/// Identifies the single-mount / single-subvolume hardlink and `rename(2)`
/// domain ONLY. On btrfs, sibling subvolumes on the same filesystem receive
/// distinct anonymous `DeviceId`s (`0:N`) that also shift across reboots —
/// never use `DeviceId` for shared space-pool accounting, quota checks, or
/// btrfs reflink domain checks; use [`SpacePoolId`] and [`FsTopology`] instead
/// (soldr#5828).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub u64);

impl DeviceId {
    /// Wrap a raw OS device identifier (`st_dev`).
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Return the underlying raw OS device identifier.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Physical storage / space-pool identity shared by all directories backed by
/// the same filesystem pool (soldr#5828).
///
/// On Linux, derived from `statvfs(2)` `f_fsid` when non-zero (which is
/// reboot-stable and identical across all sibling btrfs subvolumes on one
/// filesystem), falling back to [`DeviceId`] only when `f_fsid` is zero
/// (e.g. `tmpfs` or virtual filesystems).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpacePoolId {
    /// Reboot-stable kernel filesystem identifier (`f_fsid`, non-zero).
    FsId(u64),
    /// Fallback device-id identity when the kernel reports `f_fsid == 0`
    /// or on non-Linux Unix targets.
    Device(DeviceId),
    /// Windows drive or volume label (e.g. `"C"`).
    VolumeLabel(String),
}

impl SpacePoolId {
    /// Stable, path-segment-safe string representation suitable for persisted
    /// `volume_key` columns and per-volume bucket names.
    #[must_use]
    pub fn to_volume_key(&self) -> String {
        match self {
            Self::FsId(id) => format!("fsid-{id:016x}"),
            Self::Device(dev) => dev.raw().to_string(),
            Self::VolumeLabel(label) => label.clone(),
        }
    }
}

impl fmt::Display for SpacePoolId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_volume_key())
    }
}

/// Filesystem topology classification for a path (soldr#5828).
///
/// Separates physical space-pool & CoW reflink identity ([`SpacePoolId`])
/// from single-subvolume / single-mount rename & hardlink identity
/// ([`DeviceId`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsTopology {
    /// Btrfs filesystem supporting CoW reflinks and subvolume snapshots.
    /// Sibling subvolumes have distinct `dev` (`st_dev`) but share `pool`.
    CheckpointingBtrfs {
        /// Shared physical space-pool identity across all subvolumes.
        pool: SpacePoolId,
        /// Per-subvolume OS device identifier (`st_dev`).
        dev: DeviceId,
    },
    /// Writable non-btrfs filesystem (ext4, xfs, tmpfs, APFS, NTFS, ...).
    NonCheckpointing {
        /// Filesystem superblock magic (`statfs.f_type` on Linux, `0` elsewhere).
        magic: i64,
        /// Physical space-pool identity for this mount.
        pool: SpacePoolId,
        /// OS device identifier (`st_dev`).
        dev: DeviceId,
    },
    /// Overlayfs (copy-up hazard) or read-only filesystem (`ST_RDONLY`,
    /// erofs, squashfs, isofs).
    OverlayOrReadOnly,
    /// Filesystem topology could not be probed.
    Unknown,
}

impl FsTopology {
    /// Physical space pool backing this path, if known.
    #[must_use]
    pub fn space_pool(&self) -> Option<&SpacePoolId> {
        match self {
            Self::CheckpointingBtrfs { pool, .. } | Self::NonCheckpointing { pool, .. } => {
                Some(pool)
            }
            Self::OverlayOrReadOnly | Self::Unknown => None,
        }
    }

    /// Raw device id (`st_dev`) for this path, if known.
    #[must_use]
    pub fn device_id(&self) -> Option<DeviceId> {
        match self {
            Self::CheckpointingBtrfs { dev, .. } | Self::NonCheckpointing { dev, .. } => Some(*dev),
            Self::OverlayOrReadOnly | Self::Unknown => None,
        }
    }

    /// True when both paths draw space from the same physical filesystem pool.
    /// Sibling btrfs subvolumes return `true` even when their `st_dev` differs.
    #[must_use]
    pub fn same_space_pool(&self, other: &Self) -> bool {
        match (self.space_pool(), other.space_pool()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// True when kernel `FICLONE` / CoW reflink can share extents between
    /// these two topologies.
    ///
    /// On btrfs, sibling subvolumes with distinct `DeviceId`s share the same
    /// reflink domain whenever they share the same [`SpacePoolId`].
    #[must_use]
    pub fn same_reflink_domain(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::CheckpointingBtrfs { pool: a, .. },
                Self::CheckpointingBtrfs { pool: b, .. },
            ) => a == b,
            (
                Self::NonCheckpointing {
                    magic: m1,
                    pool: p1,
                    dev: d1,
                },
                Self::NonCheckpointing {
                    magic: m2,
                    pool: p2,
                    dev: d2,
                },
            ) => m1 == m2 && p1 == p2 && d1 == d2,
            _ => false,
        }
    }

    /// True when `rename(2)` can move an entry atomically between these two
    /// paths without `EXDEV`.
    ///
    /// Sibling btrfs subvolumes have distinct `DeviceId`s so `rename(2)` across
    /// them returns `EXDEV` even though they share a [`SpacePoolId`].
    #[must_use]
    pub fn same_rename_domain(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::CheckpointingBtrfs { pool: p1, dev: d1 },
                Self::CheckpointingBtrfs { pool: p2, dev: d2 },
            ) => p1 == p2 && d1 == d2,
            (
                Self::NonCheckpointing {
                    pool: p1, dev: d1, ..
                },
                Self::NonCheckpointing {
                    pool: p2, dev: d2, ..
                },
            ) => p1 == p2 && d1 == d2,
            _ => false,
        }
    }

    /// True when this path sits on a checkpointing btrfs filesystem.
    #[must_use]
    pub fn is_checkpointing_btrfs(&self) -> bool {
        matches!(self, Self::CheckpointingBtrfs { .. })
    }

    /// True when this topology is known with certainty not to support CoW
    /// reflinks (Linux ext4, tmpfs, ramfs, or read-only/overlayfs).
    #[must_use]
    pub fn is_known_non_reflink(&self) -> bool {
        const EXT4_SUPER_MAGIC: i64 = 0xEF53;
        const TMPFS_MAGIC: i64 = 0x0102_1994;
        const RAMFS_MAGIC: i64 = 0x8584_58F6;
        match self {
            Self::OverlayOrReadOnly => true,
            Self::NonCheckpointing { magic, .. } => {
                matches!(*magic, EXT4_SUPER_MAGIC | TMPFS_MAGIC | RAMFS_MAGIC)
            }
            Self::CheckpointingBtrfs { .. } | Self::Unknown => false,
        }
    }
}

/// What writing a hard link to a file on this volume costs (soldr#5193).
///
/// `link(2)` on an overlayfs file that still lives in a lower layer copies the
/// whole file up into the upper first. On a Forge Dell that upper is a per-job
/// RAM tmpfs, so hardlinking a shared read-only toolchain duplicated it into
/// RAM on every job. Callers that want to deduplicate by hardlink must match
/// on this and treat anything but [`VolumeKind::Writable`] as a read-only
/// source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    /// An ordinary writable filesystem: a hard link is a metadata write.
    Writable,
    /// overlayfs: a link may copy a lower-layer file up into the upper.
    CopyOnWriteOverlay,
    /// Mounted read-only (EROFS, squashfs, or an `ro` mount).
    ReadOnly,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_sibling_subvolumes_share_space_pool_and_reflink_domain_not_rename_domain() {
        let shared_pool = SpacePoolId::FsId(0xdead_beef_cafe_babe);
        let home_subvol = FsTopology::CheckpointingBtrfs {
            pool: shared_pool.clone(),
            dev: DeviceId::new(40),
        };
        let work_subvol = FsTopology::CheckpointingBtrfs {
            pool: shared_pool,
            dev: DeviceId::new(41),
        };

        assert!(home_subvol.same_space_pool(&work_subvol));
        assert!(home_subvol.same_reflink_domain(&work_subvol));
        assert!(
            !home_subvol.same_rename_domain(&work_subvol),
            "distinct btrfs subvolumes have distinct st_dev so cross-subvol rename(2) hits EXDEV"
        );
        assert_eq!(
            home_subvol.space_pool().unwrap().to_volume_key(),
            work_subvol.space_pool().unwrap().to_volume_key(),
            "persisted volume_key must match across sibling subvolumes"
        );
        assert_eq!(
            home_subvol.space_pool().unwrap().to_volume_key(),
            "fsid-deadbeefcafebabe"
        );
    }

    #[test]
    fn distinct_btrfs_filesystems_do_not_share_space_pool_or_reflink_domain() {
        let fs_a = FsTopology::CheckpointingBtrfs {
            pool: SpacePoolId::FsId(0x1111),
            dev: DeviceId::new(40),
        };
        let fs_b = FsTopology::CheckpointingBtrfs {
            pool: SpacePoolId::FsId(0x2222),
            dev: DeviceId::new(41),
        };
        assert!(!fs_a.same_space_pool(&fs_b));
        assert!(!fs_a.same_reflink_domain(&fs_b));
        assert!(!fs_a.same_rename_domain(&fs_b));
    }

    #[test]
    fn ext4_and_tmpfs_are_known_non_reflink_while_btrfs_and_xfs_are_not() {
        let ext4 = FsTopology::NonCheckpointing {
            magic: 0xEF53,
            pool: SpacePoolId::FsId(0xabcd),
            dev: DeviceId::new(1),
        };
        let xfs = FsTopology::NonCheckpointing {
            magic: 0x5846_5342,
            pool: SpacePoolId::FsId(0xabcd),
            dev: DeviceId::new(2),
        };
        let btrfs = FsTopology::CheckpointingBtrfs {
            pool: SpacePoolId::FsId(0xabcd),
            dev: DeviceId::new(3),
        };
        assert!(ext4.is_known_non_reflink());
        assert!(FsTopology::OverlayOrReadOnly.is_known_non_reflink());
        assert!(!xfs.is_known_non_reflink());
        assert!(!btrfs.is_known_non_reflink());
        assert!(!FsTopology::Unknown.is_known_non_reflink());
    }
}
