//! Windows fs implementation index.
pub(crate) mod contention;
pub(crate) mod identity;
pub(crate) mod links;
pub(crate) mod page_cache;
pub(crate) mod permissions;
pub(crate) mod positioned_io;
pub(crate) mod replace;
pub(crate) mod sendfile;
pub(crate) mod volume;

/// Windows `OsString` is WTF-16 and does not admit arbitrary raw Unix byte
/// sequences, so returns `None`.
pub(crate) fn os_string_from_raw_unix_bytes(_bytes: &[u8]) -> Option<std::ffi::OsString> {
    None
}
