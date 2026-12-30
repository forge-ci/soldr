//! Windows host CPU utilization and memory headroom via Win32 APIs.

use super::resources::memory_headroom;
use crate::host::pressure::{
    CpuTicks, HostPressure, MemoryBoundary, MemoryHeadroom, Pressure, StallTotals,
};

pub(crate) const PRESSURE_SUPPORTED: bool = true;

pub(crate) fn read_cpu_ticks() -> Option<CpuTicks> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: all three pointers reference live, aligned `FILETIME` values
    // owned by this stack frame.
    let ok = unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) };
    if ok == 0 {
        return None;
    }
    ticks_from_system_times(filetime_u64(idle), filetime_u64(kernel), filetime_u64(user))
}

/// No PSI on this platform (soldr#4902): callers fall back to a fixed deadline.
/// No PSI on this platform (soldr#4902).
/// No CFS quota on this platform (soldr#4937).
pub(crate) fn read_cpu_quota_cpus() -> Option<f64> {
    None
}

/// No CFS throttling counters on this platform (soldr#4937).
pub(crate) fn read_cpu_throttle_counters() -> Option<(u64, u64)> {
    None
}

/// No PSI stall counters on this platform (soldr#4997).
pub(crate) fn read_stall_totals() -> Option<StallTotals> {
    None
}

pub(crate) fn read_cpu_pressure() -> Option<Pressure> {
    None
}

pub(crate) fn read_memory_pressure() -> Option<Pressure> {
    None
}

pub(crate) fn read_memory_headroom() -> MemoryHeadroom {
    memory_headroom()
}

pub(crate) fn read_pressure(previous: &mut Option<CpuTicks>) -> Option<HostPressure> {
    let current = read_cpu_ticks();
    let last = std::mem::replace(previous, current)?;
    let cpu_busy = cpu_percent(last, current?)?;
    let headroom = read_memory_headroom();
    Some(HostPressure {
        cpu_busy,
        cpu: None,
        memory: None,
        io: None,
        cgroup_memory: None,
        available_bytes: headroom.available_bytes,
        effective_memory_limit_bytes: headroom.effective_memory_limit_bytes,
        memory_boundary: MemoryBoundary::UnboundedHost,
        cpu_throttled: None,
    })
}

fn filetime_u64(ft: windows_sys::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Win32 `GetSystemTimes` reports `kernel` inclusive of `idle`.
fn ticks_from_system_times(idle: u64, kernel: u64, user: u64) -> Option<CpuTicks> {
    let busy = kernel.checked_sub(idle)?.checked_add(user)?;
    let total = kernel.checked_add(user)?;
    Some((total, busy))
}

fn cpu_percent(last: CpuTicks, now: CpuTicks) -> Option<f64> {
    let total = now.0.checked_sub(last.0)?;
    let busy = now.1.checked_sub(last.1)?;
    if total == 0 || busy > total {
        return None;
    }
    Some(100.0 * busy as f64 / total as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_times_exclude_idle_from_busy_and_compute_percent() {
        let t0 = ticks_from_system_times(700, 800, 200).unwrap();
        let t1 = ticks_from_system_times(750, 880, 220).unwrap();
        assert_eq!(t0, (1000, 300));
        assert_eq!(t1, (1100, 350));
        assert_eq!(cpu_percent(t0, t1), Some(50.0));
        assert_eq!(cpu_percent(t0, t0), None);
    }

    #[test]
    fn memory_headroom_picks_tighter_of_physical_and_commit() {
        let gib = 1024 * 1024 * 1024;
        let headroom =
            super::super::resources::headroom_from_status(8 * gib, 16 * gib, 2 * gib, 20 * gib);
        assert_eq!(headroom.available_bytes, Some(2 * gib));
        assert_eq!(headroom.effective_memory_limit_bytes, Some(16 * gib));
    }
}
