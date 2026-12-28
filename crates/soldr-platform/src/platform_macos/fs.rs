//! macOS fs implementation index.
pub(crate) mod contention;
pub(crate) mod identity;
pub(crate) mod links;
pub(crate) mod page_cache;
pub(crate) mod permissions;
pub(crate) mod positioned_io;
pub(crate) mod replace;
pub(crate) mod sendfile;
pub(crate) mod volume;

/// Construct an `OsString` from arbitrary raw Unix path bytes (including
/// non-UTF-8 byte sequences) for OS-native path testing.
pub(crate) fn os_string_from_raw_unix_bytes(bytes: &[u8]) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt as _;
    Some(std::ffi::OsString::from_vec(bytes.to_vec()))
}
