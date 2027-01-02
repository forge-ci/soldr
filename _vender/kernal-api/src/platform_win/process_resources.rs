//! What a Windows process holds.
//!
//! Windows has no per-process handle limit. Telling handles apart means
//! duplicating each one and asking for its type, which can block forever on a
//! pipe that is in use, so kinds and closed peers are not reported.

use std::io;
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessHandleCount, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::platform::process::resources::{Reading, ResourceSnapshot};

/// From the `FILETIME` epoch, 1601, to the Unix epoch.
const UNIX_EPOCH_IN_FILETIME: u64 = 116_444_736_000_000_000;

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Read what `pid` holds.
pub fn snapshot(pid: u32) -> io::Result<ResourceSnapshot> {
    // SAFETY: scalar arguments; `Owned` closes the handle.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Owned(process);
    let times = times(process.0);
    let memory = super::process_usage::memory_counters(pid);
    Ok(ResourceSnapshot {
        pid,
        open_handles: Reading::or_unavailable(handle_count(process.0)),
        handle_limit: Reading::Unsupported,
        handle_kinds: Reading::Unsupported,
        closed_peers: Reading::Unsupported,
        threads: Reading::or_unavailable(thread_count(pid)),
        resident_bytes: Reading::or_unavailable(
            memory.map(|counters| counters.WorkingSetSize as u64),
        ),
        peak_resident_bytes: Reading::or_unavailable(
            memory.map(|counters| counters.PeakWorkingSetSize as u64),
        ),
        cpu_time: Reading::or_unavailable(times.map(|(cpu, _)| cpu)),
        context_switches: Reading::Unsupported,
        started_at: Reading::or_unavailable(times.map(|(_, started)| started)),
    })
}

fn handle_count(process: HANDLE) -> Option<u64> {
    let mut count = 0_u32;
    // SAFETY: `process` is open and `count` is live and writable.
    (unsafe { GetProcessHandleCount(process, &mut count) } != 0).then_some(u64::from(count))
}

/// CPU time and start time.
fn times(process: HANDLE) -> Option<(Duration, SystemTime)> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: `process` is open and the four outputs are live and writable.
    if unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // Units of 100 ns.
    let units =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let duration = |units: u64| Duration::from_nanos(units.saturating_mul(100));
    let since_epoch = units(created).checked_sub(UNIX_EPOCH_IN_FILETIME)?;
    Some((
        duration(units(kernel).saturating_add(units(user))),
        SystemTime::UNIX_EPOCH.checked_add(duration(since_epoch))?,
    ))
}

fn thread_count(pid: u32) -> Option<u64> {
    // SAFETY: scalar arguments; `Owned` closes the handle.
    let listing = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if listing == INVALID_HANDLE_VALUE {
        return None;
    }
    let listing = Owned(listing);
    // SAFETY: an all-zero entry is valid, and the API needs `dwSize`.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: `listing` is open and `entry` is live with its size set.
    let mut more = unsafe { Process32FirstW(listing.0, &mut entry) };
    while more != 0 {
        if entry.th32ProcessID == pid {
            return Some(u64::from(entry.cntThreads));
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(listing.0, &mut entry) };
    }
    None
}
