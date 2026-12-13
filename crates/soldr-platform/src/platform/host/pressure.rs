//! Periodic host utilization and pressure sampling.

/// Host pressure stall information as a percentage of the last ten seconds.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pressure {
    /// Time at least one task was delayed.
    pub some: f64,
    /// Time all non-idle tasks were delayed.
    pub full: f64,
}

impl Pressure {
    /// Whether either kind of stall has reached its threshold.
    pub fn at_least(self, some: f64, full: f64) -> bool {
        self.some >= some || self.full >= full
    }

    /// Component-wise worst pressure across two boundaries (for example, a
    /// cgroup hierarchy and the host).
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            some: self.some.max(other.some),
            full: self.full.max(other.full),
        }
    }
}

/// Immediate memory headroom reading that does not require a CPU delta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryHeadroom {
    /// Effective host and cgroup memory headroom.
    pub available_bytes: Option<u64>,
    /// Minimum of host physical memory and the governing cgroup limit.
    pub effective_memory_limit_bytes: Option<u64>,
    /// Whether a cgroup boundary is tighter than host availability.
    pub available_is_cgroup: bool,
}

/// CPU utilization over one sampling interval and the current PSI averages.
#[derive(Clone, Copy, Debug)]
pub struct HostPressure {
    /// Percent of aggregate CPU time spent executing work, including nice work.
    pub cpu_busy: f64,
    /// CPU scheduling pressure.
    pub cpu: Pressure,
    /// Memory reclaim and allocation pressure.
    pub memory: Pressure,
    /// I/O pressure.
    pub io: Pressure,
    /// Cgroup memory PSI when available.
    pub cgroup_memory: Option<Pressure>,
    /// Effective host and cgroup memory headroom.
    pub available_bytes: Option<u64>,
    /// Minimum of host physical memory and the governing cgroup limit.
    pub effective_memory_limit_bytes: Option<u64>,
    /// Whether the cgroup is the tighter memory boundary.
    pub available_is_cgroup: bool,
    /// soldr#4937: share of the job cgroup's CFS periods that were throttled
    /// since the previous sample (0.0..=1.0). `None` without a quota or on the
    /// first sample. A throttled cgroup freezes every task in it at once.
    pub cpu_throttled: Option<f64>,
}

pub(crate) type CpuTicks = (u64, u64);

/// A host pressure probe with a per-instance CPU delta baseline.
#[derive(Default)]
pub struct PressureSampler {
    previous: Option<CpuTicks>,
    previous_throttle: Option<(u64, u64)>,
}

impl PressureSampler {
    /// Whether this operating system implements the pressure probe.
    pub const fn supported() -> bool {
        crate::platform_imp::host::PRESSURE_SUPPORTED
    }

    /// Construct a sampler whose CPU baseline is already captured so the first
    /// periodic tick can return a full sample.
    #[must_use]
    pub fn primed() -> Self {
        Self {
            previous: crate::platform_imp::host::read_cpu_ticks(),
            previous_throttle: crate::platform_imp::host::read_cpu_throttle_counters(),
        }
    }

    /// Read immediate memory headroom without waiting for a CPU tick delta.
    #[must_use]
    pub fn sample_memory_headroom() -> MemoryHeadroom {
        crate::platform_imp::host::read_memory_headroom()
    }

    /// Memory PSI right now, preferring the caller's own cgroup hierarchy and
    /// falling back to the host. `None` where PSI is unavailable.
    #[must_use]
    pub fn sample_memory_pressure() -> Option<Pressure> {
        crate::platform_imp::host::read_memory_pressure()
    }

    /// CPU PSI right now, preferring the caller's own cgroup hierarchy (where
    /// CFS quota throttling shows up as stall time) and falling back to the
    /// host. `None` where PSI is unavailable.
    #[must_use]
    pub fn sample_cpu_pressure() -> Option<Pressure> {
        crate::platform_imp::host::read_cpu_pressure()
    }

    /// Sample host utilization and pressure. The first reading sets the CPU
    /// baseline, and incomplete or unavailable readings return `None`.
    pub fn sample(&mut self) -> Option<HostPressure> {
        let mut sample = crate::platform_imp::host::read_pressure(&mut self.previous)?;
        let now = crate::platform_imp::host::read_cpu_throttle_counters();
        let before = std::mem::replace(&mut self.previous_throttle, now);
        sample.cpu_throttled = throttled_share(before, now);
        Some(sample)
    }

    /// Cumulative share of CFS periods the caller's cgroup hierarchy has been
    /// throttled for (soldr#4937). `None` without a CPU quota.
    #[must_use]
    pub fn sample_cpu_throttle_share() -> Option<f64> {
        let (periods, throttled) = crate::platform_imp::host::read_cpu_throttle_counters()?;
        throttled_share(Some((0, 0)), Some((periods, throttled)))
    }

    /// The tightest CPU quota (in CPUs) of the caller's cgroup hierarchy, or
    /// `None` when none is set (soldr#4937).
    #[must_use]
    pub fn cpu_quota_cpus() -> Option<f64> {
        crate::platform_imp::host::read_cpu_quota_cpus()
    }
}

/// Share of periods throttled between two cumulative `(periods, throttled)`
/// readings. `None` when either is missing or no period elapsed.
fn throttled_share(before: Option<(u64, u64)>, now: Option<(u64, u64)>) -> Option<f64> {
    let ((p0, t0), (p1, t1)) = (before?, now?);
    let periods = p1.checked_sub(p0).filter(|periods| *periods > 0)?;
    let throttled = t1.saturating_sub(t0).min(periods);
    Some(throttled as f64 / periods as f64)
}

#[cfg(test)]
mod throttle_tests {
    use super::throttled_share;

    #[test]
    fn share_is_the_delta_of_throttled_over_elapsed_periods() {
        assert_eq!(
            throttled_share(Some((100, 10)), Some((200, 35))),
            Some(0.25)
        );
        assert_eq!(throttled_share(Some((100, 10)), Some((100, 10))), None);
        assert_eq!(throttled_share(None, Some((1, 1))), None);
        assert_eq!(throttled_share(Some((5, 0)), Some((3, 0))), None);
    }
}
