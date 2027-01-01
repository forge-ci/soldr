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
    if soft >= hard {
        return None;
    }
    set_open_file_soft_limit(hard).ok()?;
    Some((soft, hard))
}

/// Another process's soft limit, where the host can report it.
pub fn process_open_file_soft_limit(pid: u32) -> Option<u64> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}
