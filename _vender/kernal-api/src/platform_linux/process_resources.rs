//! What a Linux process holds, from `/proc`, and from `poll` for this process.

use std::io;
use std::time::{Duration, SystemTime};

use crate::platform::process::resources::{
    ClosedPeerSocket, HandleKinds, HandleLimit, PeerState, Reading, ResourceSnapshot,
};

/// Read what `pid` holds.
pub fn snapshot(pid: u32) -> io::Result<ResourceSnapshot> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let own = pid == std::process::id();
    let handles = open_handles(pid);
    let kibibytes = |key| {
        let kib = field(&status, key)?.strip_suffix("kB")?.trim();
        Some(kib.parse::<u64>().ok()?.saturating_mul(1024))
    };
    let (cpu_time, started_at) = times(pid);
    Ok(ResourceSnapshot {
        pid,
        open_handles: match &handles {
            Ok(handles) => Reading::Value(handles.len() as u64),
            Err(_) => Reading::Unavailable,
        },
        handle_limit: Reading::or_unavailable(handle_limit(pid)),
        handle_kinds: match &handles {
            Ok(handles) => Reading::Value(count_kinds(handles)),
            Err(_) => Reading::Unavailable,
        },
        // No host call reports the state of another process's sockets.
        closed_peers: match &handles {
            Ok(handles) if own => Reading::or_unavailable(closed_peers(handles).ok()),
            _ if own => Reading::Unavailable,
            _ => Reading::Unsupported,
        },
        threads: Reading::or_unavailable(
            field(&status, "Threads:").and_then(|value| value.parse().ok()),
        ),
        resident_bytes: Reading::or_unavailable(kibibytes("VmRSS:")),
        peak_resident_bytes: Reading::or_unavailable(kibibytes("VmHWM:")),
        cpu_time,
        context_switches: Reading::or_unavailable(if own {
            own_context_switches()
        } else {
            thread_context_switches(pid)
        }),
        started_at,
    })
}

enum Kind {
    Socket { inode: u64 },
    Pipe,
    File,
    Other,
}

struct Handle {
    descriptor: libc::c_int,
    kind: Kind,
}

/// Every descriptor, without the one that this listing opens itself.
fn open_handles(pid: u32) -> io::Result<Vec<Handle>> {
    use std::os::unix::ffi::OsStrExt as _;

    let directory = format!("/proc/{pid}/fd");
    let mut handles = Vec::new();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let Some(descriptor) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A descriptor can close between the listing and this.
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.as_os_str().as_bytes();
        if target == directory.as_bytes() {
            continue;
        }
        handles.push(Handle {
            descriptor,
            kind: kind_of(target),
        });
    }
    Ok(handles)
}

fn kind_of(target: &[u8]) -> Kind {
    if let Some(inode) = target.strip_prefix(b"socket:[") {
        let inode = inode.strip_suffix(b"]").unwrap_or(inode);
        let inode = std::str::from_utf8(inode)
            .ok()
            .and_then(|inode| inode.parse().ok());
        Kind::Socket {
            inode: inode.unwrap_or_default(),
        }
    } else if target.starts_with(b"pipe:[") {
        Kind::Pipe
    } else if target.starts_with(b"/") {
        Kind::File
    } else {
        Kind::Other
    }
}

fn count_kinds(handles: &[Handle]) -> HandleKinds {
    let mut kinds = HandleKinds::default();
    for handle in handles {
        match handle.kind {
            Kind::Socket { .. } => kinds.sockets += 1,
            Kind::Pipe => kinds.pipes += 1,
            Kind::File => kinds.files += 1,
            Kind::Other => kinds.other += 1,
        }
    }
    kinds
}

/// `POLLHUP` means both directions are closed. A TCP peer that closed its
/// socket shows only as `POLLRDHUP`, like one that merely stopped sending.
fn closed_peers(handles: &[Handle]) -> io::Result<Vec<ClosedPeerSocket>> {
    let sockets: Vec<(libc::c_int, u64)> = handles
        .iter()
        .filter_map(|handle| match handle.kind {
            Kind::Socket { inode } => Some((handle.descriptor, inode)),
            _ => None,
        })
        .collect();
    let mut polled: Vec<libc::pollfd> = sockets
        .iter()
        .map(|(fd, _)| libc::pollfd {
            fd: *fd,
            events: libc::POLLRDHUP,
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
        .zip(&sockets)
        .filter_map(|(polled, (descriptor, inode))| {
            let state = if polled.revents & libc::POLLHUP != 0 {
                PeerState::Closed
            } else if polled.revents & libc::POLLRDHUP != 0 {
                PeerState::HalfClosed
            } else {
                return None;
            };
            Some(ClosedPeerSocket {
                handle: u64::from(descriptor.unsigned_abs()),
                object: *inode,
                state,
            })
        })
        .collect())
}

fn field<'a>(status: &'a str, key: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(str::trim)
}

fn handle_limit(pid: u32) -> Option<HandleLimit> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let mut values = field(&limits, "Max open files")?.split_whitespace();
    let mut next = || match values.next()? {
        "unlimited" => Some(None),
        value => value.parse().ok().map(Some),
    };
    Some(HandleLimit {
        soft: next()?,
        hard: next()?,
    })
}

/// CPU time and start time, both counted in clock ticks.
fn times(pid: u32) -> (Reading<Duration>, Reading<SystemTime>) {
    // SAFETY: `sysconf` takes a scalar and has no other precondition.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let ticks = |ticks: u64| {
        let per_second = u64::try_from(per_second).ok().filter(|ticks| *ticks > 0)?;
        Some(Duration::from_secs_f64(ticks as f64 / per_second as f64))
    };
    let cpu_time = super::process_usage::cpu_ticks_for_pid(pid).and_then(ticks);
    let started_at = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `comm` may contain spaces or ')'; field 22 is the 20th after it.
        let start = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
        let host = std::fs::read_to_string("/proc/stat").ok()?;
        let boot = Duration::from_secs(field(&host, "btime")?.parse().ok()?);
        SystemTime::UNIX_EPOCH.checked_add(boot + ticks(start.parse().ok()?)?)
    };
    (
        Reading::or_unavailable(cpu_time),
        Reading::or_unavailable(started_at()),
    )
}

/// Includes threads that have ended, which `/proc` forgets.
fn own_context_switches() -> Option<u64> {
    // SAFETY: zeroed POD that the call fills.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is live, writable storage for the duration of the call.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return None;
    }
    let count = |value: libc::c_long| u64::try_from(value).ok();
    Some(count(usage.ru_nvcsw)?.saturating_add(count(usage.ru_nivcsw)?))
}

fn thread_context_switches(pid: u32) -> Option<u64> {
    let mut total = 0_u64;
    for task in std::fs::read_dir(format!("/proc/{pid}/task"))
        .ok()?
        .flatten()
    {
        // A thread can end between the listing and this.
        let Ok(status) = std::fs::read_to_string(task.path().join("status")) else {
            continue;
        };
        for key in ["voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:"] {
            total = total.saturating_add(field(&status, key)?.parse().ok()?);
        }
    }
    Some(total)
}
