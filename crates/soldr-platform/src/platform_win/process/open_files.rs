//! Windows has no `RLIMIT_NOFILE`; handles are bounded by memory.

/// Unsupported on this host: there is no limit to raise.
pub fn raise_open_file_limit() -> std::io::Result<(u64, u64)> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Unsupported on this host.
pub fn open_file_limits() -> std::io::Result<(u64, u64)> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Unsupported on this host.
pub fn set_open_file_soft_limit(_soft: u64) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// Another process's soft limit. This host does not report it.
pub fn process_open_file_soft_limit(_pid: u32) -> Option<u64> {
    None
}
