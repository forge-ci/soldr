//! Open-file-descriptor limit (`RLIMIT_NOFILE`) and leaked descriptors.

use crate::platform::process::open_files::HungUpSocket;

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

/// Raise the soft limit to the hard limit. Returns `(inherited, now)`.
pub fn raise_open_file_limit() -> std::io::Result<(u64, u64)> {
    let (soft, hard) = open_file_limits()?;
    if soft >= hard {
        return Ok((soft, soft));
    }
    set_open_file_soft_limit(hard)?;
    Ok((soft, hard))
}

/// How many descriptors this process has open.
pub fn open_handle_count() -> std::io::Result<u64> {
    // The listing itself holds one.
    Ok((std::fs::read_dir("/proc/self/fd")?.count() as u64).saturating_sub(1))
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

/// Sockets this process still holds although the peer has closed its end.
///
/// The kernel reports `POLLHUP` for them. A healthy owner closes such a socket
/// at once, so one that stays in this list is a leaked descriptor.
pub fn hung_up_sockets() -> std::io::Result<Vec<HungUpSocket>> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    let mut polled: Vec<libc::pollfd> = std::fs::read_dir("/proc/self/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .map(|fd| libc::pollfd {
            fd,
            events: 0,
            revents: 0,
        })
        .collect();
    // SAFETY: `polled` is a live, initialised array of exactly `len` entries,
    // and a zero timeout never blocks. A closed descriptor yields `POLLNVAL`.
    if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(polled
        .iter()
        .filter(|entry| entry.revents & libc::POLLHUP != 0)
        .filter_map(|entry| {
            let metadata = std::fs::metadata(format!("/proc/self/fd/{}", entry.fd)).ok()?;
            metadata.file_type().is_socket().then(|| HungUpSocket {
                descriptor: entry.fd,
                inode: metadata.ino(),
            })
        })
        .collect())
}
