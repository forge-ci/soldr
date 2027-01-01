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

/// How many handles this process has open.
pub fn open_handle_count() -> std::io::Result<u64> {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut count = 0_u32;
    // SAFETY: the pseudo-handle needs no closing and `count` is live and writable.
    if unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(u64::from(count))
}

/// Another process's soft limit. This host does not report it.
pub fn process_open_file_soft_limit(_pid: u32) -> Option<u64> {
    None
}

/// Unsupported on this host: leaked sockets are only detected on Linux.
pub fn hung_up_sockets() -> std::io::Result<Vec<crate::platform::process::open_files::HungUpSocket>>
{
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}
