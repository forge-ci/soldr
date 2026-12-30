//! macOS host CPU utilization and memory headroom via Mach & sysctl.

use super::resources::{
    available_physical_memory_bytes, mach_host_port, total_physical_memory_bytes,
};
use crate::host::pressure::{
    CpuTicks, HostPressure, MemoryBoundary, MemoryHeadroom, Pressure, StallTotals,
};

pub(crate) const PRESSURE_SUPPORTED: bool = true;

pub(crate) fn read_cpu_ticks() -> Option<CpuTicks> {
    let host = mach_host_port();
    let mut info = std::mem::MaybeUninit::<libc::host_cpu_load_info_data_t>::zeroed();
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `info` provides `HOST_CPU_LOAD_INFO_COUNT` 32-bit words of
    // storage for `HOST_CPU_LOAD_INFO`, matching the Mach contract.
    let status = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            info.as_mut_ptr().cast::<libc::integer_t>(),
            &raw mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: `host_statistics` succeeded and initialized `info`.
    let info = unsafe { info.assume_init() };
    let user = u64::from(info.cpu_ticks[libc::CPU_STATE_USER as usize]);
    let system = u64::from(info.cpu_ticks[libc::CPU_STATE_SYSTEM as usize]);
    let idle = u64::from(info.cpu_ticks[libc::CPU_STATE_IDLE as usize]);
    let nice = u64::from(info.cpu_ticks[libc::CPU_STATE_NICE as usize]);
    let busy = user.checked_add(system)?.checked_add(nice)?;
    let total = busy.checked_add(idle)?;
    Some((total, busy))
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
    MemoryHeadroom {
        available_bytes: available_physical_memory_bytes(),
        effective_memory_limit_bytes: total_physical_memory_bytes(),
        memory_boundary: MemoryBoundary::UnboundedHost,
    }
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
        memory_boundary: headroom.memory_boundary,
        // macOS has no CFS bandwidth control, so no throttled share (#4939).
        cpu_throttled: None,
    })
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
    fn cpu_percent_computes_busy_fraction_and_rejects_stale_samples() {
        assert_eq!(cpu_percent((1000, 200), (1100, 225)), Some(25.0));
        assert_eq!(cpu_percent((1000, 200), (1000, 200)), None);
        assert_eq!(cpu_percent((1000, 200), (900, 200)), None);
    }

    #[test]
    fn live_mach_probes_report_ticks_and_memory() {
        assert!(read_cpu_ticks().is_some());
        let headroom = read_memory_headroom();
        assert!(headroom.available_bytes.is_some_and(|bytes| bytes > 0));
        assert!(headroom
            .effective_memory_limit_bytes
            .is_some_and(|bytes| bytes > 0));
    }
}
