//! Linux volume identity and free-space probes.

use std::io;
use std::path::Path;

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

/// Classify the filesystem holding `path` (its nearest existing ancestor).
pub fn kind(path: &Path) -> crate::platform::fs::volume::VolumeKind {
    use std::os::unix::ffi::OsStrExt as _;

    let existing = path
        .ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or_else(|| Path::new("/"));
    let Ok(c_path) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
        return crate::platform::fs::volume::VolumeKind::Writable;
    };
    let mut vfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `vfs` is a valid out pointer;
    // `assume_init` runs only after statvfs returned 0 and filled it.
    let read_only = unsafe { libc::statvfs(c_path.as_ptr(), vfs.as_mut_ptr()) } == 0
        && unsafe { vfs.assume_init() }.f_flag & libc::ST_RDONLY != 0;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: as above, for statfs.
    let magic = if unsafe { libc::statfs(c_path.as_ptr(), fs.as_mut_ptr()) } == 0 {
        #[allow(clippy::unnecessary_cast)]
        Some(unsafe { fs.assume_init() }.f_type as i64)
    } else {
        None
    };
    classify(magic, read_only)
}

fn classify(magic: Option<i64>, read_only: bool) -> crate::platform::fs::volume::VolumeKind {
    use crate::platform::fs::volume::VolumeKind;
    const OVERLAYFS_SUPER_MAGIC: i64 = 0x794c_7630;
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
    use super::classify;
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
}
