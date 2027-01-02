//! Open-file-descriptor limit (`RLIMIT_NOFILE`).

/// Current `(soft, hard)` limits.
pub fn open_file_limits() -> std::io::Result<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a live, writable `rlimit` for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((limit.rlim_cur, limit.rlim_max))
}

/// Set the soft limit, leaving the hard limit unchanged.
pub fn set_open_file_soft_limit(soft: u64) -> std::io::Result<()> {
    let (_, hard) = open_file_limits()?;
    let limit = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: `limit` is a live, initialised `rlimit` for the duration of the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// `OPEN_MAX` from `<sys/syslimits.h>`. The `libc` crate does not export it for
/// Apple targets.
const OPEN_MAX: u64 = 10_240;

/// Raise the soft limit as far as the host allows. Returns `(inherited, now)`.
pub fn raise_open_file_limit() -> std::io::Result<(u64, u64)> {
    let (soft, hard) = open_file_limits()?;
    // Darwin fails with EINVAL above `kern.maxfilesperproc`, even under an
    // unlimited hard limit. `OPEN_MAX` is accepted, so retry with it.
    let mut failure = None;
    for target in [hard, hard.min(OPEN_MAX)] {
        if soft >= target {
            break;
        }
        match set_open_file_soft_limit(target) {
            Ok(()) => return Ok((soft, target)),
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok((soft, soft)), Err)
}

/// How many descriptors this process has open.
pub fn open_handle_count() -> std::io::Result<u64> {
    // The listing itself holds one.
    Ok((std::fs::read_dir("/dev/fd")?.count() as u64).saturating_sub(1))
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
