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

/// Raise the soft limit to the hard limit. Returns `(before, after)` when it
/// changed.
pub fn raise_open_file_limit() -> Option<(u64, u64)> {
    let (soft, hard) = open_file_limits().ok()?;
    // Darwin refuses a soft NOFILE above OPEN_MAX even under an unlimited hard
    // limit.
    let target = hard.min(libc::OPEN_MAX as u64);
    if soft >= target {
        return None;
    }
    set_open_file_soft_limit(target).ok()?;
    Some((soft, target))
}

/// Another process's soft limit. This host does not report it.
pub fn process_open_file_soft_limit(_pid: u32) -> Option<u64> {
    None
}
