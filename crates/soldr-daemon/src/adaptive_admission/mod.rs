//! Cross-platform pressure and memory headroom policy for the daemon's weighted compiler budget.

use crate::platform::host::pressure::{HostPressure, MemoryBoundary};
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
const LIMIT_DWELL: Duration = Duration::from_secs(5);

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
}

// Keep the raw slot count private even to the admission and capacity modules,
// backed by `BoundedConcurrency` so `floor <= current <= ceiling` holds by
// construction (soldr#4968 / soldr#5136).
mod limit {
    use super::Target;
    use soldr_core::core::BoundedConcurrency;
    use std::num::NonZeroUsize;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) struct CompileLimit(BoundedConcurrency);

    impl CompileLimit {
        pub(super) fn new(slots: usize, target: Target) -> Self {
            let floor = NonZeroUsize::new(target.floor.max(1)).unwrap_or(NonZeroUsize::MIN);
            let ceiling = NonZeroUsize::new(target.ceiling.max(floor.get())).unwrap_or(floor);
            let bounded = BoundedConcurrency::at_floor(floor, ceiling).set(slots);
            Self(bounded)
        }

        pub(super) fn slots(self) -> usize {
            self.0.current().get()
        }
    }
}

use limit::CompileLimit;

#[derive(Clone, Copy)]
struct History {
    limit: CompileLimit,
    dwell: Duration,
    quiet_for: Duration,
}

struct Decision {
    limit: CompileLimit,
    reason: Cow<'static, str>,
}

impl Decision {
    fn new(target: Target, slots: usize, reason: impl Into<Cow<'static, str>>) -> Self {
        let limit = CompileLimit::new(slots, target);
        let mut reason = reason.into();
        if slots < limit.slots() {
            reason = Cow::Owned(format!("topology floor ({reason})"));
        }
        Self { limit, reason }
    }
}

#[derive(Clone, Copy)]
enum MemoryInput {
    Headroom,
    EffectiveLimit,
    ConfiguredBudget,
}

impl MemoryInput {
    fn reason(self, signals: HostPressure) -> &'static str {
        match self {
            Self::Headroom if signals.is_cgroup_capped() => "cgroup memory headroom",
            Self::Headroom => "host memory headroom",
            Self::EffectiveLimit => "effective memory limit",
            Self::ConfiguredBudget => "configured memory budget",
        }
    }
}

/// Raw memory estimate. The topology floor is applied when this becomes a
/// compile limit, so a small estimate can only suppress growth above the floor.
fn memory_cap(target: Target, available: u64, memory_limit: Option<u64>) -> (usize, MemoryInput) {
    let (bytes, input) = [
        (available, MemoryInput::Headroom),
        (
            memory_limit.unwrap_or(u64::MAX),
            MemoryInput::EffectiveLimit,
        ),
        (
            target.memory.limit_bytes.unwrap_or(u64::MAX),
            MemoryInput::ConfiguredBudget,
        ),
    ]
    .into_iter()
    .min_by_key(|(bytes, _)| *bytes)
    .expect("memory estimates include headroom");
    let slots =
        bytes.saturating_sub(target.memory.reserve_bytes) / target.memory.per_slot_bytes.max(1);
    (usize::try_from(slots).unwrap_or(usize::MAX), input)
}

/// Maximum effective LLVM worker parallelism priced by [`codegen_cost`] for
/// incremental debug builds (soldr#5768, T6-9). Cargo passes `-C incremental=`
/// without `-C codegen-units`, which defaults rustc to 256 small incremental
/// shards; charging all 128 cores (18 units / 9 slots) starved 128-core hosts
/// down to 7 concurrent compiles. Capping incremental builds to 16 effective
/// workers yields `<= 4` units (2 slots; `<= 6` even with LTO), matching
/// non-incremental defaults while measured unit memory history still weights
/// genuinely heavy crates.
const MAX_INCREMENTAL_CODEGEN_WORKERS: usize = 16;

/// Sustained `full` memory PSI percentage required to block growth or shrink
/// when the host has no binding cgroup memory cap and abundant `MemAvailable`
/// (>= 25% of effective memory limit, soldr#5768 T6-9, soldr#5833 Adv-6.11).
pub(crate) const ABUNDANT_MEMORY_PSI_FULL_THRESHOLD: f64 = 5.0;

/// Shared writeback-PSI filter predicate used by both `adaptive_admission` and
/// `psi_memory_guard` (soldr#5833, Adv-6.11).
///
/// Returns `true` only when no binding cgroup memory limit applies AND
/// effective available memory is at least 25% of the effective memory limit.
pub(crate) fn abundant_unbounded_memory_for(
    boundary: MemoryBoundary,
    available_bytes: Option<u64>,
    effective_limit_bytes: Option<u64>,
) -> bool {
    if boundary.is_cgroup_capped() {
        return false;
    }
    let (Some(available), Some(limit)) =
        (available_bytes, effective_limit_bytes.filter(|&b| b > 0))
    else {
        return false;
    };
    available >= limit / 4
}

fn abundant_unbounded_memory(signals: HostPressure) -> bool {
    abundant_unbounded_memory_for(
        signals.memory_boundary,
        signals.available_bytes,
        signals.effective_memory_limit_bytes,
    )
}

fn memory_psi_blocks_growth(
    signals: HostPressure,
    psi: crate::platform::host::pressure::Pressure,
) -> bool {
    if abundant_unbounded_memory(signals) {
        psi.full >= ABUNDANT_MEMORY_PSI_FULL_THRESHOLD
    } else {
        psi.at_least(1.0, 0.25)
    }
}

fn memory_psi_saturates(
    signals: HostPressure,
    psi: crate::platform::host::pressure::Pressure,
) -> bool {
    if abundant_unbounded_memory(signals) {
        psi.full >= ABUNDANT_MEMORY_PSI_FULL_THRESHOLD
    } else {
        psi.at_least(4.0, 1.0)
    }
}

fn growth_blocker(signals: HostPressure) -> Option<&'static str> {
    if signals
        .cgroup_memory
        .is_some_and(|psi| memory_psi_blocks_growth(signals, psi))
    {
        Some("cgroup memory PSI")
    } else if signals
        .memory
        .is_some_and(|psi| memory_psi_blocks_growth(signals, psi))
    {
        Some("host memory PSI")
    } else if signals.io.is_some_and(|psi| psi.at_least(5.0, 1.0)) {
        Some("I/O pressure")
    } else if signals
        .cpu_throttled
        .is_some_and(|share| share > CPU_THROTTLED_GROW)
    {
        Some("CPU quota throttling")
    } else if signals.cpu_busy < 72.0 && !signals.cpu.is_some_and(|psi| psi.at_least(15.0, 1.0)) {
        None
    } else {
        Some("CPU pressure")
    }
}

fn low_pressure(signals: HostPressure) -> bool {
    signals.available_bytes.is_some() && growth_blocker(signals).is_none()
}

/// Pure policy. Limits are in codegen-equivalent slots.
fn admission(target: Target, signals: Option<HostPressure>, history: History) -> Decision {
    let keep = |slots, reason| Decision::new(target, slots, reason);
    if !target.adaptive() {
        return keep(target.floor, "fixed compile budget");
    }
    let slots = history.limit.slots();
    let Some(signals) = signals else {
        return keep(target.floor, "host telemetry unavailable");
    };
    let Some(available) = signals.available_bytes else {
        return keep(target.floor, "memory headroom unavailable");
    };
    let memory_limit = signals
        .effective_memory_limit_bytes
        .filter(|bytes| *bytes > 0);
    let total = memory_limit.unwrap_or(0);
    let critical = GIB.max(total / 20);
    let growth_min = (2 * GIB).max(total.saturating_mul(15) / 100);
    let (slots_max, input) = memory_cap(target, available, memory_limit);
    let memory_constrained =
        |slots, input: MemoryInput| Decision::new(target, slots, input.reason(signals));

    if available < critical {
        return memory_constrained(1, MemoryInput::Headroom);
    }
    if slots > slots_max {
        return memory_constrained(slots_max, input);
    }
    let cgroup_memory_pressure = signals
        .cgroup_memory
        .is_some_and(|psi| memory_psi_saturates(signals, psi));
    let saturation = if cgroup_memory_pressure {
        Some("cgroup memory PSI")
    } else if signals
        .memory
        .is_some_and(|psi| memory_psi_saturates(signals, psi))
    {
        Some("host memory PSI")
    } else if signals.io.is_some_and(|psi| psi.at_least(12.0, 3.0)) {
        Some("I/O pressure")
    } else if signals
        .cpu_throttled
        .is_some_and(|share| share >= CPU_THROTTLED_SHRINK)
    {
        Some("CPU quota throttling")
    } else if signals.cpu.is_some_and(|psi| psi.at_least(30.0, 3.0)) || signals.cpu_busy >= 90.0 {
        Some("CPU saturation")
    } else {
        None
    };
    if let Some(reason) = saturation {
        let next = if history.dwell >= LIMIT_DWELL || slots == target.floor {
            slots.saturating_sub((slots / 4).max(1))
        } else {
            slots
        };
        return keep(next, reason);
    }

    let (next, reason) = if let Some(reason) = growth_blocker(signals) {
        (slots, reason)
    } else if available < growth_min {
        return memory_constrained(slots, MemoryInput::Headroom);
    } else if history.dwell < LIMIT_DWELL || history.quiet_for < LIMIT_DWELL {
        (slots, "low-pressure recovery dwell")
    } else {
        (
            slots.saturating_add((slots / 4).max(1)),
            "CPU and memory headroom and low PSI",
        )
    };
    if slots_max <= next && slots_max < target.ceiling {
        return memory_constrained(slots_max, input);
    }
    if target.ceiling <= next {
        return keep(next, "adaptive ceiling");
    }
    keep(next, reason)
}

pub(super) fn adaptive_enabled(env: Option<&str>, config: Option<bool>) -> bool {
    env.map(str::trim) != Some("0") && config.unwrap_or(true)
}

pub(super) fn codegen_cost(args: &[String], cores: usize) -> usize {
    let options = crate::memory_estimate::codegen_options(args);
    let raw_workers = options.units().max(1) as usize;
    let workers = if options.incremental() {
        raw_workers.min(MAX_INCREMENTAL_CODEGEN_WORKERS)
    } else {
        raw_workers
    };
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
/// slot and let two compiles run. Memory weight still applies via `Demand`.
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

/// CPU units of one compile. Its memory share is separate
/// ([`capacity::Demand`]).
pub(super) fn compile_cost(metadata: bool, adaptive: bool, codegen: usize) -> usize {
    if adaptive && !metadata {
        codegen
    } else {
        1
    }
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
