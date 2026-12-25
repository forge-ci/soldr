//! Admission that spends each unit's measured memory history (soldr#3152 step 4b).
//!
//! The owner chose a per-unit history over a command-line-feature estimate.
//! Scored on #3250's CI run, every unit measuring >= 256 MiB was within 1.35x
//! of its remembered tree peak; the only large errors were first sightings of
//! short compiles (a single spawn-instant reading just above the 8 MiB floor).
//!
//! soldr#4331 turned it into **weighted** admission: a trusted unit holds as
//! many compiler slots as its headroomed remembered peak needs out of the
//! memory available right now ([`history_weight`]). A trusted history
//! overrides the cold-start name and extern-size rules in `amalgamation.rs`,
//! which only apply to a unit the machine has not measured yet.

use crate::daemon::unit_memory_history::UnitMemory;

/// Measurements a unit needs before its history drives admission. A first
/// sighting can be a spawn-instant reading (CI: `proc_macro2` remembered 9.2
/// MiB, measured 166.7 MiB).
pub(crate) const MIN_TRUSTED_SAMPLES: u64 = 2;

/// Headroom applied to the remembered tree peak, as a ratio `NUM / DEN`.
/// Covers the worst heavy-unit ratio seen in CI (1.35x).
const HEADROOM_NUM: u64 = 3;
const HEADROOM_DEN: u64 = 2;

/// Remembered peaks below this never probe host memory: a unit this small
/// cannot need half of any machine soldr builds on, and the probe reads cgroup
/// files and `/proc/meminfo`.
pub(crate) const PROBE_THRESHOLD_BYTES: u64 = 256 * 1024 * 1024;

fn trusted(unit: Option<UnitMemory>) -> Option<UnitMemory> {
    unit.filter(|unit| unit.samples >= MIN_TRUSTED_SAMPLES)
}

/// Whether a remembered unit has enough measurements to drive admission.
pub(crate) fn is_trusted(unit: Option<UnitMemory>) -> bool {
    trusted(unit).is_some()
}

/// Whether a remembered unit is large enough to be worth a memory probe.
pub(crate) fn worth_probing(unit: Option<UnitMemory>) -> bool {
    trusted(unit).is_some_and(|unit| unit.tree_peak_rss_bytes >= PROBE_THRESHOLD_BYTES)
}

/// Assumed tree peak for a cold-start heavy unit (soldr#4331): no trusted
/// history, but it matches the name lists or the heavy `--test` link size.
/// Calibrated from the worst measured kill these rules were added for
/// (`soldr_cli --test` dying above 5 GiB, see `amalgamation.rs`), rounded up.
pub(crate) const COLD_START_HEAVY_PEAK_BYTES: u64 = 6 * 1024 * 1024 * 1024;

/// Slots for a cold-start heavy unit: [`history_weight`] on the assumed peak.
/// Every slot when memory cannot be read, the old exclusive protection. On a
/// two-slot 7 GiB hosted runner this is still both slots.
pub(crate) fn cold_start_weight(available: Option<u64>, max: u32) -> u32 {
    let assumed = UnitMemory {
        peak_rss_bytes: COLD_START_HEAVY_PEAK_BYTES,
        tree_peak_rss_bytes: COLD_START_HEAVY_PEAK_BYTES,
        updated_ms: 0,
        samples: MIN_TRUSTED_SAMPLES,
    };
    history_weight(Some(assumed), available, max).unwrap_or(max.max(1))
}

/// Weighted admission (soldr#4331): how many of the `max` compiler slots a
/// trusted, remembered unit should hold so the slots it shares with other
/// compiles stay within the memory available right now.
///
/// `max` is the adaptive ceiling and the answer is a share of it. Admission
/// takes the same share of the slots it grants from (soldr#5284).
///
/// Each slot is worth `available / max` bytes. A unit takes as many slots as
/// its headroomed remembered peak needs, between 1 and `max`. On a two-slot
/// hosted runner this reduces to the previous all-or-nothing rule (a unit is
/// exclusive when 1.5x its peak exceeds half of `available`), while a large
/// host lets a multi-GiB link run beside everything else.
///
/// `None` when the history is untrusted (fewer than [`MIN_TRUSTED_SAMPLES`])
/// or memory cannot be read: the caller falls back to its cold-start rule.
pub(crate) fn history_weight(
    unit: Option<UnitMemory>,
    available: Option<u64>,
    max: u32,
) -> Option<u32> {
    let unit = trusted(unit)?;
    let available = available?;
    let max = max.max(1);
    let needed = unit.tree_peak_rss_bytes.saturating_mul(HEADROOM_NUM) / HEADROOM_DEN;
    let per_slot = (available / u64::from(max)).max(1);
    let slots = needed.div_ceil(per_slot).clamp(1, u64::from(max));
    Some(u32::try_from(slots).unwrap_or(max))
}

/// Memory available to compilers right now: the smaller of cgroup headroom
/// (reclaimable page cache excluded, soldr#4012) and `MemAvailable`, either
/// alone when only one can be read. `None` when neither can be read.
#[cfg(test)]
pub(crate) fn available_bytes(
    snapshot: &soldr_platform::host::resources::HostResourceSnapshot,
) -> Option<u64> {
    match (snapshot.cgroup_headroom(), snapshot.system_available_bytes) {
        (Some(cgroup), Some(host)) => Some(cgroup.min(host)),
        (cgroup, host) => cgroup.or(host),
    }
}

#[cfg(test)]
#[path = "history_admission_tests.rs"]
mod tests;
