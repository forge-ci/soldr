//! Host-neutral filesystem facade.
//!
//! Owns stable file identity and same-file comparison, link/reparse
//! classification, symlink creation/removal, owner-only/writable/executable
//! permissions, atomic replacement and open-running-image retirement,
//! volume identity and free-space probes, cache-to-target delivery
//! capability probing, positional I/O, and the normalization of OS-specific
//! lock/contention errors. Callers retain archive traversal, cache/hash
//! policy, retry policy, and authorization to delete or replace data.

pub mod contention;
pub mod delivery_probe;
pub mod identity;
pub mod links;
pub mod page_cache;
pub mod permissions;
pub mod positioned_io;
pub mod replace;
pub mod sendfile;
pub mod volume;

/// Whether any process still holds a file open for writing (soldr#3350).
pub mod writers {
    pub use kernal_api::platform::fs::{await_no_writers, WriterWait};
}

/// Copy-on-write clone of one file (soldr#4033): fails rather than copying
/// when the filesystem pair cannot share extents.
pub mod reflink {
    pub use kernal_api::platform::fs::reflink_file;
}

/// Construct a native `OsString` from raw Unix byte sequence on Unix hosts, or
/// return `None` on Windows where OS strings are UTF-16 (soldr#5600).
#[must_use]
pub fn os_string_from_unix_bytes(bytes: &[u8]) -> Option<std::ffi::OsString> {
    crate::platform_imp::fs::os_string_from_unix_bytes(bytes)
}

/// Construct an `OsString` from arbitrary raw Unix path bytes (including
/// non-UTF-8 sequences) on Unix hosts, or `None` on Windows.
#[must_use]
pub fn os_string_from_raw_unix_bytes(bytes: &[u8]) -> Option<std::ffi::OsString> {
    os_string_from_unix_bytes(bytes)
}
