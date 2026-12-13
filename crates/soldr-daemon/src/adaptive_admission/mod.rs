//! Cross-platform pressure and memory headroom policy for the daemon's weighted compiler budget.

use crate::platform::host::pressure::{HostPressure, MemoryHeadroom};
use soldr_core::core::jobs::{JobsSource, ResolvedJobs};
use std::borrow::Cow;
use std::time::Duration;

const GIB: u64 = 1024 * 1024 * 1024;
// Total codegen-equivalent slots each need about 1 GiB above the reserve.
const PER_SLOT_BYTES: u64 = GIB;

/// soldr#4937: share of the job cgroup's CFS periods throttled since the last
/// tick. At 10% the quota is the bottleneck (shrink); above 2% do not grow.
const CPU_THROTTLED_SHRINK: f64 = 0.10;
const CPU_THROTTLED_GROW: f64 = 0.02;

pub(crate) mod capacity;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
pub(super) struct MemoryBudget {
    pub reserve_bytes: u64,
    pub per_slot_bytes: u64,
    pub limit_bytes: Option<u64>,
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self {
            reserve_bytes: 2 * GIB,
            per_slot_bytes: PER_SLOT_BYTES,
            limit_bytes: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub floor: usize,
    pub ceiling: usize,
    pub(super) memory: MemoryBudget,
    pub(super) logical_cpus: usize,
}

impl Target {
    pub(crate) fn new(
        resolved: ResolvedJobs,
        enabled: bool,
        supported: bool,
        logical: usize,
        ceiling: Option<usize>,
    ) -> Self {
        let floor = resolved.jobs;
        let ceiling = if enabled && supported && resolved.source == JobsSource::Default {
            ceiling
                .unwrap_or_else(|| logical.saturating_mul(4))
                .min(u32::MAX as usize / 2)
                .max(floor)
        } else {
            floor
        };
        Self {
            floor,
            ceiling,
            memory: MemoryBudget::default(),
            logical_cpus: logical,
        }
    }

    /// soldr#4937: inside a CPU-quota cgroup (a CI job container) the quota, not
    /// the host, bounds what can run at once. Growth stops at the quota plus
    /// two (the same SMT-style slack as the default floor); the floor and a
    /// host without a quota are unchanged.
    #[must_use]
    pub(crate) fn capped_to_cpu_quota(mut self, quota_cpus: Option<f64>) -> Self {
        let Some(quota) = quota_cpus.filter(|quota| quota.is_finite() && *quota > 0.0) else {
            return self;
        };
        let cap = (quota.ceil() as usize).saturating_add(2);
        if cap < self.ceiling {
            self.ceiling = cap.max(self.floor);
        }
        self
    }

    pub(crate) fn adaptive(self) -> bool {
        self.ceiling > self.floor
    }

    pub(super) fn startup_floor(self) -> usize {
        self.floor.min(memory_slots_max(self, u64::MAX, 0))
    }
}

#[derive(Clone, Copy)]
struct History {
    slots: usize,
    dwell: Duration,
}

struct Decision {
    slots: usize,
    reason: Cow<'static, str>,
    report_constraint: bool,
}

/// Maximum total codegen-equivalent slots supported by current memory headroom
/// and the governing memory limit. Always at least 1 so forward progress cannot
/// deadlock, and allowed to drop below `target.floor` when memory is tight.
pub(super) fn memory_slots_max(target: Target, available: u64, memory_limit: u64) -> usize {
    let per_slot = target.memory.per_slot_bytes.max(1);
    let avail_slots = available.saturating_sub(target.memory.reserve_bytes) / per_slot;
    let memory_limit = (memory_limit > 0).then_some(memory_limit);
    let total_cap = memory_limit
        .into_iter()
        .chain(target.memory.limit_bytes)
        .min()
        .map_or(u64::MAX, |bytes| {
            bytes.saturating_sub(target.memory.reserve_bytes) / per_slot
        });
    let bounded = usize::try_from(avail_slots.min(total_cap)).unwrap_or(usize::MAX);
    bounded.clamp(1, target.ceiling.max(1))
}

/// Immediate memory cap for startup (before the first CPU/PSI tick arrives).
pub(super) fn startup_memory_cap(
    target: Target,
    headroom: MemoryHeadroom,
) -> Option<(usize, Cow<'static, str>)> {
    if !target.adaptive() {
        return None;
    }
    let available = headroom.available_bytes?;
    let memory_limit = headroom.effective_memory_limit_bytes.unwrap_or(0);
    let critical = GIB.max(memory_limit / 20);
    let slots = if available < critical {
        1
    } else {
        memory_slots_max(target, available, memory_limit)
    };
    if slots >= target.startup_floor() {
        return None;
    }
    Some((
        slots,
        memory_headroom_reason(available, headroom.available_is_cgroup),
    ))
}

fn memory_headroom_reason(available: u64, is_cgroup: bool) -> Cow<'static, str> {
    Cow::Owned(format!(
        "{} memory headroom {:.1} GiB",
        if is_cgroup { "cgroup" } else { "host" },
        available as f64 / GIB as f64,
    ))
}

/// Pure policy. Limits are in codegen-equivalent slots.
fn admission(target: Target, signals: Option<HostPressure>, history: History) -> Decision {
    let keep = |slots, reason| Decision {
        slots,
        reason: Cow::Borrowed(reason),
        report_constraint: false,
    };
    if !target.adaptive() {
        return keep(target.startup_floor(), "fixed compile budget");
    }
    let slots = history.slots.clamp(1, target.ceiling);
    let Some(signals) = signals else {
        return keep(target.startup_floor(), "host telemetry unavailable");
    };
    let Some(available) = signals.available_bytes else {
        return keep(target.startup_floor(), "memory headroom unavailable");
    };
    let memory_limit = signals.effective_memory_limit_bytes.unwrap_or(0);
    let critical = GIB.max(memory_limit / 20);
    let growth_min = (2 * GIB).max(memory_limit.saturating_mul(15) / 100);
    let slots_max = memory_slots_max(target, available, memory_limit);
    let memory_constrained = |slots| Decision {
        slots,
        reason: memory_headroom_reason(available, signals.available_is_cgroup),
        report_constraint: true,
    };

    if available < critical {
        return memory_constrained(1);
    }
    if slots > slots_max {
        return memory_constrained(slots_max);
    }
    // soldr#4858: memory headroom is fine here, so a limit below the floor is
    // stale (an earlier throttle, or a PSI shrink under the old policy) and
    // must recover to the floor rather than staying pinned.
    let slots = slots.max(target.floor.min(slots_max));
    if history.dwell < Duration::from_secs(5) {
        return keep(slots, "minimum dwell");
    }

    let cgroup_memory_pressure = signals
        .cgroup_memory
        .is_some_and(|psi| psi.at_least(4.0, 1.0));
    let memory_pressure = cgroup_memory_pressure || signals.memory.at_least(4.0, 1.0);
    let saturation = if cgroup_memory_pressure {
        Some("cgroup memory PSI")
    } else if signals.memory.at_least(4.0, 1.0) {
        Some("host memory PSI")
    } else if signals.io.at_least(12.0, 3.0) {
        Some("I/O pressure")
    } else if signals
        .cpu_throttled
        .is_some_and(|share| share >= CPU_THROTTLED_SHRINK)
    {
        Some("CPU quota throttling")
    } else if signals.cpu.at_least(30.0, 3.0) || signals.cpu_busy >= 90.0 {
        Some("CPU saturation")
    } else {
        None
    };
    if let Some(reason) = saturation {
        // soldr#4858: every PSI-driven shrink stops at the topology floor (or
        // the current count when memory headroom already put it lower). Only
        // real memory headroom (`memory_slots_max`, `critical`) may take the
        // limit below the floor; a PSI reading alone, which a busy neighbour
        // in a shared cgroup hierarchy can hold above threshold forever,
        // pinned fresh idle daemons at 1 slot.
        let floor = target.floor.min(slots);
        let mut decision = keep(slots.saturating_sub((slots / 4).max(1)).max(floor), reason);
        decision.report_constraint = memory_pressure;
        return decision;
    }

    if signals.cpu_busy < 72.0
        && !signals.cpu.at_least(15.0, 1.0)
        && !signals.memory.at_least(1.0, 0.25)
        && !signals.io.at_least(5.0, 1.0)
        && !signals
            .cpu_throttled
            .is_some_and(|share| share > CPU_THROTTLED_GROW)
    {
        if available < growth_min {
            return memory_constrained(slots);
        }
        let next = (slots + (slots / 4).max(1)).min(target.ceiling);
        if next > slots_max {
            return memory_constrained(slots_max);
        }
        return keep(next, "CPU and memory headroom and low PSI");
    }
    keep(slots, "within hysteresis band")
}

pub(super) fn adaptive_enabled(env: Option<&str>, config: Option<bool>) -> bool {
    env.map(str::trim) != Some("0") && config.unwrap_or(true)
}

pub(super) fn codegen_cost(args: &[String], cores: usize) -> usize {
    let options = crate::memory_estimate::codegen_options(args);
    let workers = options.units().max(1) as usize;
    let lto_extra = match options.lto() {
        crate::memory_estimate::LtoMode::Off => 0,
        crate::memory_estimate::LtoMode::Thin => 1,
        crate::memory_estimate::LtoMode::Fat => 2,
    };
    // One extra half-slot per eight additional LLVM workers, plus an LTO
    // surcharge for cross-CGU bitcode memory. The existing memory weight can
    // still charge more for unusually large crates.
    2 + workers.min(cores.max(1)).saturating_sub(1).div_ceil(8) + lto_extra
}

/// soldr#4740: at `limit <= 2` slots a normal 16-CGU compile costs 2 slots
/// and would monopolise the whole budget, so cap the CPU-weight part at one
/// slot and let two compiles run. Memory weight still applies via `compile_cost`.
pub(super) fn cap_codegen_at_low_limit(
    codegen: usize,
    limit: usize,
    units_per_slot: usize,
) -> usize {
    if limit <= 2 {
        codegen.min(units_per_slot.max(1))
    } else {
        codegen
    }
}

pub(super) fn compile_cost(
    memory_weight: u32,
    metadata: bool,
    adaptive: bool,
    codegen: usize,
) -> usize {
    let cpu = if adaptive && !metadata { codegen } else { 1 };
    (memory_weight as usize).max(cpu)
}

pub(super) fn metadata_only(args: &[String]) -> bool {
    let mut outputs = args
        .iter()
        .enumerate()
        .filter_map(|(index, arg)| {
            if arg == "--emit" {
                args.get(index + 1).map(String::as_str)
            } else {
                arg.strip_prefix("--emit=")
            }
        })
        .flat_map(|emit| emit.split(','))
        .map(|output| output.split('=').next().unwrap_or(output));
    let mut metadata = false;
    for output in &mut outputs {
        match output {
            "metadata" => metadata = true,
            "dep-info" => {}
            _ => return false,
        }
    }
    metadata
}
