//! Request-local limits for the opt-in managed rustc frontend experiment (#4980).
//! Sample the client before SESSION transport and the worker at compiler launch.
//! Only the admission registry sees the envelope. Cache inputs and the compiler
//! environment keep the original value.
use crate::core::EnvKey;
use crate::daemon::unit_memory_history::UnitMemory;
use crate::platform::host::pressure::PressureSampler;
use crate::resident_compile_admission::CompileAdmissionGuard;

const MIB: u64 = 1024 * 1024;

/// Typed reason explaining which bound capped the managed frontend width
/// (soldr#4980, soldr#5753).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrontendLimitReason {
    Queued,
    Pressure,
    Duration,
    Memory,
    Capacity,
}

impl FrontendLimitReason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Pressure => "pressure",
            Self::Duration => "duration",
            Self::Memory => "memory",
            Self::Capacity => "capacity",
        }
    }
}

impl std::fmt::Display for FrontendLimitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    cpus: usize,
    available: u64,
}

impl Limits {
    fn sample() -> Self {
        let mut cpus = std::thread::available_parallelism().map_or(1, usize::from);
        if let Some(quota) = PressureSampler::cpu_quota_cpus() {
            cpus = cpus.min((quota as usize).max(1));
        }
        let available = PressureSampler::sample_memory_headroom()
            .available_bytes
            .unwrap_or(0);
        Self { cpus, available }
    }
}

/// Attach the requesting wrapper's current envelope only for the explicit
/// trial. A pinned width, including the default numeric seed, passes through.
pub fn stamp_client_limits(key: &str, value: &mut String) {
    if key == EnvKey::ZccacheFrontendJobs.name() && value == "adaptive" {
        let Limits { cpus, available } = Limits::sample();
        *value = format!("adaptive:{cpus}:{available}");
    }
}

pub(crate) fn take_client_limits(env: &mut [(String, String)]) -> Option<Limits> {
    let (_, value) = env
        .iter_mut()
        .find(|(k, _)| k == EnvKey::ZccacheFrontendJobs.name())?;
    let (cpus, available) = value.strip_prefix("adaptive:")?.split_once(':')?;
    let limits = Limits {
        cpus: cpus.parse().ok()?,
        available: available.parse().ok()?,
    };
    *value = "adaptive".into();
    Some(limits)
}

fn memory_ceiling(available: u64, remembered: Option<UnitMemory>) -> usize {
    let peak = remembered.map_or(1024 * MIB, |u| u.tree_peak_rss_bytes.max(u.peak_rss_bytes));
    // Keep two GiB clear plus the baseline compiler. Trial allowance per
    // extra worker is a quarter of the last peak, at least 256 MiB.
    let spare = available.saturating_sub(2048 * MIB).saturating_sub(peak);
    let extras = spare / (peak / 4).max(256 * MIB);
    1 + extras.min(7) as usize
}

pub(crate) fn select(
    guard: &mut CompileAdmissionGuard,
    unit: Option<&str>,
    history: Option<UnitMemory>,
) -> usize {
    let Some((caller, queued, previous_ms, wait_us)) =
        crate::admission_progress::frontend_request(unit)
    else {
        return 1;
    };
    let worker = Limits::sample();
    let cpus = caller.cpus.min(worker.cpus);
    let available = caller.available.min(worker.available);
    let pressure = PressureSampler::sample_memory_pressure().is_some_and(|p| p.at_least(1.0, 0.1))
        || PressureSampler::sample_cpu_pressure().is_some_and(|p| p.at_least(20.0, 10.0));
    let memory = memory_ceiling(available, history);
    // Avoid spending startup overhead again on previously short compiles.
    let runtime = match previous_ms {
        Some(0..=249) => 1,
        Some(250..=999) => 2,
        Some(1000..=2999) => 4,
        _ => 8,
    };
    let ceiling = if pressure { 1 } else { memory.min(runtime) };
    let width = guard.permit.reserve_frontend(cpus, ceiling, queued);
    let reason = if queued > 0 {
        FrontendLimitReason::Queued
    } else if pressure {
        FrontendLimitReason::Pressure
    } else if runtime < memory.min(cpus) {
        FrontendLimitReason::Duration
    } else if memory < cpus.min(8) {
        FrontendLimitReason::Memory
    } else {
        FrontendLimitReason::Capacity
    };
    // The normal daemon subscriber filters INFO. The opt-in trace goes to
    // daemon-spawn.log, separate from the compiler's diagnostic stream.
    eprintln!(
        "soldr-daemon: frontend unit={unit:?} client_cpus={} worker_cpus={} client_memory={} worker_memory={} queued={queued} wait_us={wait_us} previous_ms={previous_ms:?} width={width} reason={reason}",
        caller.cpus, worker.cpus, caller.available, worker.available,
    );
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_budget_client_envelope_is_private() {
        let key = EnvKey::ZccacheFrontendJobs.name();
        let mut env = [(key.to_owned(), "adaptive:4:1024".to_owned())];
        assert_eq!(
            take_client_limits(&mut env),
            Some(Limits {
                cpus: 4,
                available: 1024
            })
        );
        assert_eq!(env[0].1, "adaptive");
        for fixed in ["0", "1", "4", "8", "bad"] {
            let mut value = fixed.to_owned();
            stamp_client_limits(key, &mut value);
            assert_eq!(value, fixed);
        }
    }

    #[test]
    fn frontend_budget_respects_memory_history() {
        let large = UnitMemory {
            peak_rss_bytes: 4096 * MIB,
            tree_peak_rss_bytes: 4096 * MIB,
            updated_ms: 0,
            samples: 4,
        };
        assert_eq!(memory_ceiling(0, None), 1);
        assert_eq!(memory_ceiling(6144 * MIB, Some(large)), 1);
        assert_eq!(memory_ceiling(7168 * MIB, Some(large)), 2);
        assert_eq!(memory_ceiling(16384 * MIB, Some(large)), 8);
    }
}
