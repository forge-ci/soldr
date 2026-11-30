//! Linux host-pressure policy for the daemon's weighted compiler budget.

use crate::platform::host::pressure::HostPressure;
use soldr_core::core::jobs::{JobsSource, ResolvedJobs};
use std::time::Duration;

pub(crate) mod capacity;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub floor: usize,
    pub ceiling: usize,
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
        Self { floor, ceiling }
    }

    pub(crate) fn adaptive(self) -> bool {
        self.ceiling > self.floor
    }
}

#[derive(Clone, Copy)]
struct History {
    slots: usize,
    dwell: Duration,
}

struct Decision {
    slots: usize,
    reason: &'static str,
}

/// Pure policy. Limits are in codegen-equivalent slots.
fn admission(target: Target, signals: Option<HostPressure>, history: History) -> Decision {
    let keep = |slots, reason| Decision { slots, reason };
    if !target.adaptive() {
        return keep(target.floor, "fixed compile budget");
    }
    let slots = history.slots.clamp(target.floor, target.ceiling);
    let Some(signals) = signals else {
        return keep(target.floor, "host telemetry unavailable");
    };
    if history.dwell < Duration::from_secs(5) {
        return keep(slots, "minimum dwell");
    }

    let saturation = if signals.memory.at_least(4.0, 1.0) {
        Some("memory pressure")
    } else if signals.io.at_least(12.0, 3.0) {
        Some("I/O pressure")
    } else if signals.cpu.at_least(30.0, 3.0) || signals.cpu_busy >= 90.0 {
        Some("CPU saturation")
    } else {
        None
    };
    if let Some(reason) = saturation {
        return keep(
            slots.saturating_sub((slots / 4).max(1)).max(target.floor),
            reason,
        );
    }

    if signals.cpu_busy < 72.0
        && !signals.cpu.at_least(15.0, 1.0)
        && !signals.memory.at_least(1.0, 0.25)
        && !signals.io.at_least(5.0, 1.0)
    {
        return keep(
            (slots + (slots / 4).max(1)).min(target.ceiling),
            "CPU headroom and low PSI",
        );
    }
    keep(slots, "within hysteresis band")
}

pub(super) fn compile_cost(memory_weight: u32, metadata: bool, adaptive: bool) -> usize {
    let cpu = if adaptive && !metadata { 2 } else { 1 };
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
