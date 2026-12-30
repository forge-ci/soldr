//! Linux `posix_fadvise(POSIX_FADV_DONTNEED)` and Btrfs `FS_NOCOW_FL` helpers
//! (soldr#4704, soldr#5833).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Linux `BTRFS_SUPER_MAGIC` (`<linux/magic.h>`).
const BTRFS_SUPER_MAGIC: i128 = 0x9123_683E;

/// Linux `FS_NOCOW_FL` (`<linux/fs.h>`, `chattr +C`).
const FS_NOCOW_FL: libc::c_int = 0x0080_0000;

/// Compute Linux `_IOR('f', 1, long)` (`FS_IOC_GETFLAGS`) for the target ABI.
const fn fs_ioc_getflags() -> libc::Ioctl {
    let dir: u32 = 2; // _IOC_READ
    let size: u32 = std::mem::size_of::<libc::c_long>() as u32;
    let ty: u32 = b'f' as u32;
    let nr: u32 = 1;
    ((dir << 30) | (size << 16) | (ty << 8) | nr) as libc::Ioctl
}

/// Compute Linux `_IOW('f', 2, long)` (`FS_IOC_SETFLAGS`) for the target ABI.
const fn fs_ioc_setflags() -> libc::Ioctl {
    let dir: u32 = 1; // _IOC_WRITE
    let size: u32 = std::mem::size_of::<libc::c_long>() as u32;
    let ty: u32 = b'f' as u32;
    let nr: u32 = 2;
    ((dir << 30) | (size << 16) | (ty << 8) | nr) as libc::Ioctl
}

pub(crate) fn drop_page_cache_range(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let off = libc::off_t::try_from(offset).unwrap_or(libc::off_t::MAX);
    let length = libc::off_t::try_from(len).unwrap_or(0);
    // SAFETY: `file.as_raw_fd()` is a live open file descriptor owned by `file`,
    // and `posix_fadvise` only advises kernel page-cache eviction with no
    // pointer dereferences.
    let rc =
        unsafe { libc::posix_fadvise(file.as_raw_fd(), off, length, libc::POSIX_FADV_DONTNEED) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

fn fd_is_btrfs(fd: std::os::fd::RawFd) -> bool {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `fd` is a valid open descriptor and `stat` is a writable stack
    // buffer sized for `libc::statfs`.
    let rc = unsafe { libc::fstatfs(fd, stat.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    // SAFETY: `fstatfs` returned 0 so `stat` is initialized.
    let stat = unsafe { stat.assume_init() };
    // libc exposes f_type as signed or unsigned depending on the Linux ABI.
    i128::from(stat.f_type) == BTRFS_SUPER_MAGIC
}

pub(crate) fn is_btrfs_path(path: &Path) -> bool {
    let mut probe = Some(path);
    while let Some(candidate) = probe {
        if let Ok(file) = File::open(candidate) {
            return fd_is_btrfs(file.as_raw_fd());
        }
        probe = candidate.parent();
    }
    false
}

pub(crate) fn try_set_nocow_on_empty_dir_or_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    // Btrfs only permits setting FS_NOCOW_FL on directories (inherited by
    // newly created children) or 0-byte regular files.
    if !meta.is_dir() && (!meta.is_file() || meta.len() != 0) {
        return false;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    else {
        return false;
    };
    let fd = file.as_raw_fd();
    if !fd_is_btrfs(fd) {
        return false;
    }
    let mut flags: libc::c_int = 0;
    // SAFETY: `fd` is a live open descriptor on Btrfs and `FS_IOC_GETFLAGS`
    // writes a single `c_int` into `&mut flags` per Linux `vfs_ioctl`.
    if unsafe { libc::ioctl(fd, fs_ioc_getflags(), &raw mut flags) } != 0 {
        return false;
    }
    if (flags & FS_NOCOW_FL) != 0 {
        return true;
    }
    flags |= FS_NOCOW_FL;
    // SAFETY: `fd` is a live open descriptor on Btrfs and `FS_IOC_SETFLAGS`
    // reads a single `c_int` from `&flags` per Linux `vfs_ioctl`.
    unsafe { libc::ioctl(fd, fs_ioc_setflags(), &raw const flags) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nocow_helper_is_safe_on_empty_files_dirs_non_empty_files_and_missing_paths() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let empty_dir = dir.path().join("db_dir");
        std::fs::create_dir_all(&empty_dir).expect("mkdir");
        let empty_file = empty_dir.join("empty.sqlite3");
        std::fs::File::create(&empty_file).expect("create empty");
        let non_empty = empty_dir.join("populated.sqlite3");
        std::fs::write(&non_empty, b"populated").expect("write non-empty");

        let on_btrfs = is_btrfs_path(&empty_dir);
        let dir_result = try_set_nocow_on_empty_dir_or_file(&empty_dir);
        let file_result = try_set_nocow_on_empty_dir_or_file(&empty_file);
        if !on_btrfs {
            assert!(!dir_result, "ext4/tmpfs must cleanly no-op");
            assert!(!file_result, "ext4/tmpfs must cleanly no-op");
        }
        assert!(
            !try_set_nocow_on_empty_dir_or_file(&non_empty),
            "non-empty regular files must be skipped"
        );
        assert!(
            !try_set_nocow_on_empty_dir_or_file(&dir.path().join("does-not-exist")),
            "missing paths must cleanly return false"
        );
    }

    #[test]
    fn ioctl_constants_match_linux_fs_h_on_64_bit() {
        if std::mem::size_of::<libc::c_long>() == 8 {
            // musl uses signed int for ioctl requests. Widening GETFLAGS to
            // u64 would sign-extend its direction bit. Compare in the ABI type.
            assert_eq!(fs_ioc_getflags(), 0x8008_6601_u32 as libc::Ioctl);
            assert_eq!(fs_ioc_setflags(), 0x4008_6602_u32 as libc::Ioctl);
        }
    }
}
