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

pub(crate) fn os_string_from_unix_bytes(bytes: &[u8]) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::OsStrExt as _;
    Some(std::ffi::OsStr::from_bytes(bytes).to_os_string())
}
