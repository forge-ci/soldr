//! Normalization of OS-specific lock/contention, directory-exists, and
//! reflink raw OS errors.
//!
//! `std` normalizes nonblocking lock collisions to
//! [`std::io::ErrorKind::WouldBlock`] on Unix, but not on Windows, where
//! `LockFileEx` reports raw `ERROR_LOCK_VIOLATION` (33) / `ERROR_SHARING_VIOLATION`
//! (32) and file locking reports `ERROR_SHARING_VIOLATION`. Callers compare
//! lock failures with this predicate instead of raw OS error codes.

/// OS-neutral classification of raw OS error codes returned by copy-on-write
/// reflink attempts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflinkRawError {
    /// Filesystem does not support reflinks (`EOPNOTSUPP` / `ENOSYS` / `ENOTTY` /
    /// Windows `ERROR_NOT_SUPPORTED` / `ERROR_INVALID_FUNCTION`).
    UnsupportedFilesystem,
    /// Source and destination reside on different filesystems (`EXDEV` /
    /// Windows `ERROR_NOT_SAME_DEVICE`).
    CrossFilesystem,
    /// Single-file incompatibility such as btrfs `FS_NOCOW_FL` (`EINVAL` /
    /// Windows `ERROR_INVALID_PARAMETER`).
    NocowMismatch,
}

pub use crate::platform_imp::fs::contention::{
    classify_reflink_raw_os_error, is_dir_already_exists_error, is_lock_contention,
};
