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
}

pub(crate) type CpuTicks = (u64, u64);

/// A host pressure probe with a per-instance CPU delta baseline.
#[derive(Default)]
pub struct PressureSampler {
    previous: Option<CpuTicks>,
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
        crate::platform_imp::host::read_pressure(&mut self.previous)
    }
}
