//! Volume identity and free-space probes.

pub use crate::platform_imp::fs::volume::{free_bytes, identity, kind, may_use_memory};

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
