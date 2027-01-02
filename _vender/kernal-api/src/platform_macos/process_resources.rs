//! What a macOS process holds, from `proc_pidinfo`, and from `poll` for this
//! process.

use std::io;
use std::time::{Duration, SystemTime};

use crate::platform::process::resources::{
    ClosedPeerSocket, HandleKinds, HandleLimit, PeerState, Reading, ResourceSnapshot,
};

/// Read what `pid` holds.
pub fn snapshot(pid: u32) -> io::Result<ResourceSnapshot> {
    let native =
        i32::try_from(pid).map_err(|error| io::Error::new(io::ErrorKind::NotFound, error))?;
    let process: libc::proc_bsdinfo = pid_info(native, libc::PROC_PIDTBSDINFO)?;
    let own = pid == std::process::id();
    let handles = open_handles(native);
    let task = pid_info::<libc::proc_taskinfo>(native, libc::PROC_PIDTASKINFO).ok();
    let from_task =
        |read: fn(&libc::proc_taskinfo) -> u64| Reading::or_unavailable(task.as_ref().map(read));
    Ok(ResourceSnapshot {
        pid,
        open_handles: match &handles {
            Ok(handles) => Reading::Value(handles.len() as u64),
            Err(_) => Reading::Unavailable,
        },
        handle_limit: if own {
            Reading::or_unavailable(own_handle_limit())
        } else {
            Reading::Unsupported
        },
        handle_kinds: match &handles {
            Ok(handles) => Reading::Value(count_kinds(handles)),
            Err(_) => Reading::Unavailable,
        },
        closed_peers: match &handles {
            Ok(handles) if own => Reading::or_unavailable(closed_peers(handles).ok()),
            _ if own => Reading::Unavailable,
            _ => Reading::Unsupported,
        },
        threads: from_task(|task| u64::from(task.pti_threadnum.unsigned_abs())),
        resident_bytes: from_task(|task| task.pti_resident_size),
        peak_resident_bytes: Reading::or_unavailable(super::process_usage::peak_rss_bytes_for_pid(
            pid,
        )),
        cpu_time: Reading::or_unavailable(
            task.as_ref().and_then(|task| {
                mach_time(task.pti_total_user.saturating_add(task.pti_total_system))
            }),
        ),
        context_switches: from_task(|task| u64::from(task.pti_csw.unsigned_abs())),
        started_at: Reading::or_unavailable(SystemTime::UNIX_EPOCH.checked_add(
            Duration::from_secs(process.pbi_start_tvsec)
                + Duration::from_micros(process.pbi_start_tvusec),
        )),
    })
}

fn pid_info<T>(pid: i32, flavor: libc::c_int) -> io::Result<T> {
    let size = std::mem::size_of::<T>();
    // SAFETY: callers pass plain C structures, for which all-zero is valid.
    let mut info: T = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is writable for exactly `size` bytes during the call.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            flavor,
            0,
            std::ptr::from_mut(&mut info).cast(),
            size as libc::c_int,
        )
    };
    if written as usize == size {
        Ok(info)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn open_handles(pid: i32) -> io::Result<Vec<libc::proc_fdinfo>> {
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer asks only for the size.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Err(io::Error::last_os_error());
    }
    // Room for descriptors that open between the two calls.
    let mut capacity = needed as usize / entry + 64;
    loop {
        // SAFETY: all-zero is a valid `proc_fdinfo`.
        let mut handles = vec![unsafe { std::mem::zeroed::<libc::proc_fdinfo>() }; capacity];
        // SAFETY: `handles` is writable for `capacity * entry` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                handles.as_mut_ptr().cast(),
                (capacity * entry) as libc::c_int,
            )
        };
        if written <= 0 {
            return Err(io::Error::last_os_error());
        }
        let count = written as usize / entry;
        if count < capacity {
            handles.truncate(count);
            return Ok(handles);
        }
        // A full buffer may have cut the list short.
        capacity *= 2;
    }
}

fn is_kind(handle: &libc::proc_fdinfo, kind: libc::c_int) -> bool {
    handle.proc_fdtype == kind.unsigned_abs()
}

fn count_kinds(handles: &[libc::proc_fdinfo]) -> HandleKinds {
    let mut kinds = HandleKinds::default();
    for handle in handles {
        if is_kind(handle, libc::PROX_FDTYPE_SOCKET) {
            kinds.sockets += 1;
        } else if is_kind(handle, libc::PROX_FDTYPE_PIPE) {
            kinds.pipes += 1;
        } else if is_kind(handle, libc::PROX_FDTYPE_VNODE) {
            kinds.files += 1;
        } else {
            kinds.other += 1;
        }
    }
    kinds
}

fn own_handle_limit() -> Option<HandleLimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is live, writable storage for the duration of the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let value = |limit: libc::rlim_t| (limit != libc::RLIM_INFINITY).then_some(limit);
    Some(HandleLimit {
        soft: value(limit.rlim_cur),
        hard: value(limit.rlim_max),
    })
}

/// This host reports `POLLHUP` for the direction that was asked about: reading
/// when the peer stopped sending, writing when it cannot receive either.
fn closed_peers(handles: &[libc::proc_fdinfo]) -> io::Result<Vec<ClosedPeerSocket>> {
    let sockets: Vec<libc::c_int> = handles
        .iter()
        .filter(|handle| is_kind(handle, libc::PROX_FDTYPE_SOCKET))
        .map(|handle| handle.proc_fd)
        .collect();
    let no_reader = hung_up(&sockets, libc::POLLOUT)?;
    let no_writer = hung_up(&sockets, libc::POLLIN)?;
    Ok(sockets
        .iter()
        .zip(no_reader.iter().zip(&no_writer))
        .filter_map(|(descriptor, closed)| {
            let state = match closed {
                (true, _) => PeerState::Closed,
                (false, true) => PeerState::HalfClosed,
                (false, false) => return None,
            };
            Some(ClosedPeerSocket {
                handle: u64::from(descriptor.unsigned_abs()),
                object: socket_identity(*descriptor)?,
                state,
            })
        })
        .collect())
}

fn hung_up(sockets: &[libc::c_int], events: libc::c_short) -> io::Result<Vec<bool>> {
    let mut polled: Vec<libc::pollfd> = sockets
        .iter()
        .map(|fd| libc::pollfd {
            fd: *fd,
            events,
            revents: 0,
        })
        .collect();
    // SAFETY: `polled` is a live, initialised array of exactly `len` entries,
    // and a zero timeout never blocks. A closed descriptor yields `POLLNVAL`.
    if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(polled
        .iter()
        .map(|polled| polled.revents & libc::POLLHUP != 0)
        .collect())
}

fn socket_identity(descriptor: libc::c_int) -> Option<u64> {
    // SAFETY: an all-zero `stat` is valid storage for the call to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `stat` is live and writable. A closed descriptor is an error.
    (unsafe { libc::fstat(descriptor, &mut stat) } == 0).then_some(stat.st_ino)
}

/// Mach time units are nanoseconds on Intel only.
#[allow(deprecated)]
fn mach_time(units: u64) -> Option<Duration> {
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `base` is live, writable storage for the duration of the call.
    if unsafe { libc::mach_timebase_info(&mut base) } != 0 || base.denom == 0 {
        return None;
    }
    let nanoseconds = u128::from(units) * u128::from(base.numer) / u128::from(base.denom);
    u64::try_from(nanoseconds).ok().map(Duration::from_nanos)
}
