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
    // reflink-copy uses windows-rs for DeviceIoControl. Its io::Error
    // conversion preserves the HRESULT, whereas std reports bare Win32
    // codes. Only unwrap HRESULT_FROM_WIN32 failures (facility 7).
    let win32 = if code.cast_unsigned() >> 16 == 0x8007 {
        code & 0xffff
    } else {
        code
    };
    match win32 {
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
        use ReflinkRawError::{CrossFilesystem, NocowMismatch, UnsupportedFilesystem};

        for (code, expected) in [
            (1, Some(UnsupportedFilesystem)),
            (50, Some(UnsupportedFilesystem)),
            (17, Some(CrossFilesystem)),
            (87, Some(NocowMismatch)),
            (5, None),   // access denied
            (32, None),  // sharing violation
            (112, None), // disk full
        ] {
            assert_eq!(classify_reflink_raw_os_error(code), expected);
            let hresult = 0x8007_0000_u32.cast_signed() | code;
            assert_eq!(classify_reflink_raw_os_error(hresult), expected);
        }
        // Same low word, but a different facility or a success status.
        for code in [0x8004_0001_u32.cast_signed(), 0x0007_0001] {
            assert_eq!(classify_reflink_raw_os_error(code), None);
        }
    }
}
