//! Windows fs implementation: contention, dir-exists, and reflink OS errors.

use crate::platform::fs::contention::ReflinkRawError;
use std::io;

/// True when `error` is a lock/sharing collision.
///
/// `std` does not normalize Windows lock errors to
/// [`io::ErrorKind::WouldBlock`]; `LockFileEx` reports raw
/// `ERROR_LOCK_VIOLATION` (33) and nonblocking sharing collisions surface
/// as `ERROR_SHARING_VIOLATION` (32).
pub fn is_lock_contention(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock || matches!(error.raw_os_error(), Some(32) | Some(33))
}

/// True when `error` indicates a target directory already exists.
pub fn is_dir_already_exists_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::IsADirectory
    )
}

/// Classify a Windows raw OS error code from a reflink attempt.
#[must_use]
pub fn classify_reflink_raw_os_error(code: i32) -> Option<ReflinkRawError> {
    match code {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SUPPORTED (50)
        1 | 50 => Some(ReflinkRawError::UnsupportedFilesystem),
        // ERROR_NOT_SAME_DEVICE (17)
        17 => Some(ReflinkRawError::CrossFilesystem),
        // ERROR_INVALID_PARAMETER (87)
        87 => Some(ReflinkRawError::NocowMismatch),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_lock_contention_recognizes_raw_errors() {
        assert!(is_lock_contention(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
        // LockFileEx reports ERROR_LOCK_VIOLATION (33); sharing
        // collisions surface as ERROR_SHARING_VIOLATION (32). std does
        // not normalize either to WouldBlock on Windows.
        assert!(is_lock_contention(&io::Error::from_raw_os_error(33)));
        assert!(is_lock_contention(&io::Error::from_raw_os_error(32)));
        assert!(!is_lock_contention(&io::Error::from(
            io::ErrorKind::NotFound
        )));
    }

    #[test]
    fn windows_classify_reflink_raw_os_error_covers_codes() {
        assert_eq!(
            classify_reflink_raw_os_error(50),
            Some(ReflinkRawError::UnsupportedFilesystem)
        );
        assert_eq!(
            classify_reflink_raw_os_error(17),
            Some(ReflinkRawError::CrossFilesystem)
        );
        assert_eq!(
            classify_reflink_raw_os_error(87),
            Some(ReflinkRawError::NocowMismatch)
        );
        assert_eq!(classify_reflink_raw_os_error(5), None);
    }
}
