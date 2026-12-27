//! Linux volume identity and free-space probes.

use std::io;
use std::path::Path;

const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;

/// Volume identity for `path`: the device id from `stat()`.
pub fn identity(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canonical).ok()?;
    Some(meta.dev().to_string())
}

/// Free space on the volume containing `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    kernal_api::platform::resources::available_space(path)
}

/// The nearest existing ancestor of `path`, NUL-terminated.
fn existing_c_path(path: &Path) -> Option<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt as _;

    let existing = path
        .ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or_else(|| Path::new("/"));
    std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()
}

/// Filesystem magic number from `statfs(2)`.
fn magic(c_path: &std::ffi::CStr) -> Option<i64> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `fs` is a valid out pointer;
    // `assume_init` runs only after statfs returned 0 and filled it.
    if unsafe { libc::statfs(c_path.as_ptr(), fs.as_mut_ptr()) } == 0 {
        #[expect(
            clippy::allow_attributes,
            reason = "f_type width varies across Linux libc/arch targets so unnecessary_cast only fires on some targets"
        )]
        #[allow(
            clippy::unnecessary_cast,
            reason = "f_type is i64 on x86_64 glibc but unsigned or narrower on musl/other arches"
        )]
        Some(unsafe { fs.assume_init() }.f_type as i64)
    } else {
        None
    }
}

/// Whether files written below `path` may live in memory (soldr#5373). True
/// for tmpfs and ramfs, and for overlayfs because its upper may be a tmpfs.
pub fn may_use_memory(path: &Path) -> bool {
    existing_c_path(path)
        .and_then(|c_path| magic(&c_path))
        .is_some_and(magic_may_use_memory)
}

fn magic_may_use_memory(magic: i64) -> bool {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    matches!(magic, TMPFS_MAGIC | RAMFS_MAGIC | OVERLAYFS_SUPER_MAGIC)
}

/// Classify the filesystem holding `path` (its nearest existing ancestor).
pub fn kind(path: &Path) -> crate::platform::fs::volume::VolumeKind {
    let Some(c_path) = existing_c_path(path) else {
        return crate::platform::fs::volume::VolumeKind::Writable;
    };
    let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `vfs` is a valid out pointer;
    // `assume_init` runs only after statvfs returned 0 and filled it.
    let read_only = unsafe { libc::statvfs(c_path.as_ptr(), vfs.as_mut_ptr()) } == 0
        && unsafe { vfs.assume_init() }.f_flag & libc::ST_RDONLY != 0;
    classify(magic(&c_path), read_only)
}

fn classify(magic: Option<i64>, read_only: bool) -> crate::platform::fs::volume::VolumeKind {
    use crate::platform::fs::volume::VolumeKind;
    const EROFS_SUPER_MAGIC_V1: i64 = 0xE0F5_E1E2;
    const SQUASHFS_MAGIC: i64 = 0x7371_7368;
    const ISOFS_SUPER_MAGIC: i64 = 0x9660;
    match magic {
        _ if read_only => VolumeKind::ReadOnly,
        Some(EROFS_SUPER_MAGIC_V1 | SQUASHFS_MAGIC | ISOFS_SUPER_MAGIC) => VolumeKind::ReadOnly,
        Some(OVERLAYFS_SUPER_MAGIC) => VolumeKind::CopyOnWriteOverlay,
        Some(_) | None => VolumeKind::Writable,
    }
}

#[cfg(test)]
mod tests {
    use super::{classify, magic_may_use_memory};
    use crate::platform::fs::volume::VolumeKind;

    #[test]
    fn overlay_and_read_only_filesystems_are_not_writable_link_sources() {
        assert_eq!(
            classify(Some(0x794c_7630), false),
            VolumeKind::CopyOnWriteOverlay
        );
        assert_eq!(classify(Some(0xE0F5_E1E2), false), VolumeKind::ReadOnly);
        assert_eq!(classify(Some(0xEF53), true), VolumeKind::ReadOnly);
        assert_eq!(classify(Some(0xEF53), false), VolumeKind::Writable);
        assert_eq!(classify(None, false), VolumeKind::Writable);
    }

    #[test]
    fn tmpfs_and_overlay_may_use_memory_and_disks_do_not() {
        for magic in [0x0102_1994, 0x8584_58f6, 0x794c_7630] {
            assert!(magic_may_use_memory(magic), "{magic:#x}");
        }
        // ext4, xfs, btrfs.
        for magic in [0xEF53, 0x5846_5342, 0x9123_683E] {
            assert!(!magic_may_use_memory(magic), "{magic:#x}");
        }
    }
}
