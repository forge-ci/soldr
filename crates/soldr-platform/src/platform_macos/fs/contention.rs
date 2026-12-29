//! macOS fs implementation: contention, dir-exists, and reflink OS errors.

use crate::platform::fs::contention::ReflinkRawError;
use std::io;

/// True when `error` is a lock collision. `std` normalizes nonblocking
/// lock failures to [`io::ErrorKind::WouldBlock`] on Unix, so no raw
/// error codes are needed.
pub fn is_lock_contention(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

/// True when `error` indicates a target directory already exists (e.g.
/// `EEXIST`, `ENOTEMPTY`, `EISDIR` on atomic directory rename).
pub fn is_dir_already_exists_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::IsADirectory
    ) || matches!(
        error.raw_os_error(),
        Some(libc::EEXIST | libc::ENOTEMPTY | libc::EISDIR)
    )
}

/// Classify a macOS raw OS error code from a reflink attempt.
#[must_use]
pub fn classify_reflink_raw_os_error(code: i32) -> Option<ReflinkRawError> {
    match code {
        libc::EOPNOTSUPP | libc::ENOTSUP | libc::ENOSYS | libc::ENOTTY => {
            Some(ReflinkRawError::UnsupportedFilesystem)
        }
        libc::EXDEV => Some(ReflinkRawError::CrossFilesystem),
        libc::EINVAL => Some(ReflinkRawError::NocowMismatch),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_lock_contention_uses_normalized_kind() {
        assert!(is_lock_contention(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
        // Raw Windows codes carry no meaning on macOS.
        assert!(!is_lock_contention(&io::Error::from_raw_os_error(33)));
    }

    #[test]
    fn macos_classify_reflink_raw_os_error_covers_nocow_unsupported_exdev_and_transient() {
        assert_eq!(
            classify_reflink_raw_os_error(libc::ENOTSUP),
            Some(ReflinkRawError::UnsupportedFilesystem)
        );
        assert_eq!(
            classify_reflink_raw_os_error(libc::ENOSYS),
            Some(ReflinkRawError::UnsupportedFilesystem)
        );
        assert_eq!(
            classify_reflink_raw_os_error(libc::EXDEV),
            Some(ReflinkRawError::CrossFilesystem)
        );
        assert_eq!(
            classify_reflink_raw_os_error(libc::EINVAL),
            Some(ReflinkRawError::NocowMismatch)
        );
        assert_eq!(classify_reflink_raw_os_error(libc::EMFILE), None);
        assert_eq!(classify_reflink_raw_os_error(libc::EEXIST), None);
    }
}
