//! Shared compiler capacity for cache misses and resident compiler processes.
//!
//! zccache calls [`HostAdmissionClassifier::acquire`] only after every cache
//! lookup has missed and retains the returned permit until the real compiler
//! exits. Resident processes reserve weighted permits from the same semaphore,
//! so a reservation of `N` leaves exactly `max - N` cache-miss compiler slots.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use kernal_api::rt::tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zccache::embedded::{
    HostAdmissionClassifier, HostAdmissionError, HostAdmissionPermit, HostCompilerRequest,
};

/// The daemon-owned capacity shared by cache-miss compilers and resident work.
#[derive(Debug)]
pub(crate) struct ResidentCompileAdmission {
    capacity: Arc<Semaphore>,
    max: usize,
    /// Slots currently held by resident leases (soldr#4331 caps weights by it).
    resident_reserved: Arc<AtomicUsize>,
    /// soldr#3152 shadow mode: where each admitted Rust compile's estimated
    /// peak memory is logged. `None` disables the log.
    estimate_log: Option<std::path::PathBuf>,
    /// soldr#3152 step 4: each unit's remembered peak, logged in shadow mode.
    unit_history: Option<crate::daemon::unit_memory_history::UnitMemoryHistory>,
}

impl ResidentCompileAdmission {
    pub(crate) fn new(max: usize) -> Self {
        assert!(max > 0, "compiler capacity must have at least one slot");
        Self {
            capacity: Arc::new(Semaphore::new(max)),
            max,
            resident_reserved: Arc::new(AtomicUsize::new(0)),
            estimate_log: None,
            unit_history: None,
        }
    }

    /// Log a shadow-mode memory estimate for every compile this classifies
    /// (soldr#3152). Admission decisions are unchanged.
    /// Include each unit's remembered peak in the shadow estimate rows.
    #[must_use]
    pub(crate) fn with_unit_history(
        mut self,
        history: crate::daemon::unit_memory_history::UnitMemoryHistory,
    ) -> Self {
        self.unit_history = Some(history);
        self
    }

    #[must_use]
    pub(crate) fn with_estimate_log(mut self, log: std::path::PathBuf) -> Self {
        self.estimate_log = Some(log);
        self
    }

    pub(crate) async fn acquire_compiler(
        &self,
    ) -> Result<OwnedSemaphorePermit, HostAdmissionError> {
        crate::admission_progress::phase(1);
        let permit = Arc::clone(&self.capacity)
            .acquire_owned()
            .await
            .map_err(|error| HostAdmissionError::new(error.to_string()))?;
        crate::admission_progress::phase(2);
        Ok(permit)
    }

    /// Reserve weighted capacity while always leaving one slot for compilers.
    pub(crate) async fn acquire_resident(
        &self,
        permits: u32,
    ) -> Result<ResidentPermit, ResidentCapacityError> {
        let permits_usize = usize::try_from(permits).unwrap_or(usize::MAX);
        if permits == 0 {
            return Err(ResidentCapacityError::Zero);
        }
        if permits_usize >= self.max {
            return Err(ResidentCapacityError::ExhaustsCompilerCapacity {
                requested: permits,
                max: self.max,
            });
        }
        let permit = Arc::clone(&self.capacity)
            .acquire_many_owned(permits)
            .await
            .map_err(|error| ResidentCapacityError::Closed(error.to_string()))?;
        self.resident_reserved
            .fetch_add(permits_usize, Ordering::Relaxed);
        Ok(ResidentPermit {
            _permit: permit,
            slots: permits_usize,
            reserved: Arc::clone(&self.resident_reserved),
        })
    }

    /// soldr#4331: how many compiler slots this request holds while it runs.
    ///
    /// A trusted measured history decides (see
    /// [`crate::history_admission::history_weight`]); the cold-start name and
    /// extern-size rules in `amalgamation.rs` only apply to a unit this machine
    /// has not measured twice, and then weigh an assumed worst-case peak
    /// against available memory ([`crate::history_admission::cold_start_weight`]). Everything else is weight 1. The weight never exceeds the
    /// slots resident leases leave to compilers, so a heavy unit cannot queue
    /// forever behind a long nextest reservation.
    fn weight_for(&self, request: &HostCompilerRequest<'_>) -> (u32, bool) {
        self.weight_for_args(
            request.family() == zccache::compiler::CompilerFamily::Rustc && !request.is_exclusive(),
            request.args(),
        )
    }

    /// [`Self::weight_for`] on plain inputs: `weighable` is a Rust compile
    /// zccache did not already make exclusive.
    fn weight_for_args(&self, weighable: bool, args: &[String]) -> (u32, bool) {
        let max = u32::try_from(self.max).unwrap_or(u32::MAX);
        let usable = max
            .saturating_sub(
                u32::try_from(self.resident_reserved.load(Ordering::Relaxed)).unwrap_or(0),
            )
            .max(1);
        if !weighable {
            // zccache's own exclusive gate already isolates a built-in heavy unit.
            return (1, false);
        }
        let unit_key = crate::memory_estimate::unit_key(args);
        let remembered = match (self.unit_history.as_ref(), unit_key.as_deref()) {
            // soldr#3686: right after a restart, wait (bounded) for the warm
            // load so the trusted history is not answered from an empty map.
            (Some(history), Some(key)) => history
                .lookup_after_load(key, crate::daemon::unit_memory_history::ADMISSION_LOAD_WAIT),
            _ => None,
        };
        let weight = if crate::history_admission::is_trusted(remembered) {
            if crate::history_admission::worth_probing(remembered) {
                let snapshot = soldr_platform::host::resources::HostResourceSnapshot::capture();
                let available = crate::history_admission::available_bytes(&snapshot);
                crate::history_admission::history_weight(remembered, available, max).unwrap_or(max)
            } else {
                1
            }
        } else if crate::amalgamation::cold_start_requires_full_width(args) {
            let snapshot = soldr_platform::host::resources::HostResourceSnapshot::capture();
            crate::history_admission::cold_start_weight(
                crate::history_admission::available_bytes(&snapshot),
                max,
            )
        } else {
            1
        };
        let weight = weight.min(usable);
        if weight > 1 {
            // Rare and decision-relevant: one line per weighted grant request.
            eprintln!(
                "soldr-daemon: compiler admission weighs {} at {weight} of {max} slots ({})",
                unit_key.as_deref().unwrap_or("<unnamed>"),
                remembered.map_or_else(
                    || "cold start, no trusted history".to_string(),
                    |unit| format!(
                        "remembered tree peak {} MiB",
                        unit.tree_peak_rss_bytes / (1024 * 1024)
                    )
                )
            );
        }
        (weight, weight >= usable && usable > 1)
    }

    /// Acquire `weight` compiler slots. The host callback runs before zccache
    /// takes its own compile slot, so waiting here holds no zccache slot.
    pub(crate) async fn acquire_weighted(
        &self,
        weight: u32,
        full_width: bool,
    ) -> Result<OwnedSemaphorePermit, HostAdmissionError> {
        crate::admission_progress::weigh(weight, full_width);
        crate::admission_progress::phase(1);
        let permit = Arc::clone(&self.capacity)
            .acquire_many_owned(weight.max(1))
            .await
            .map_err(|error| HostAdmissionError::new(error.to_string()))?;
        crate::admission_progress::phase(2);
        Ok(permit)
    }

    #[cfg(test)]
    fn available_permits(&self) -> usize {
        self.capacity.available_permits()
    }
}

impl HostAdmissionClassifier for ResidentCompileAdmission {
    fn requires_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
    ) -> Result<bool, HostAdmissionError> {
        // soldr#4331: Soldr's own heavy units are weighted in `acquire`, not
        // sent to zccache's all-or-nothing resource lock, which held a compile
        // slot while it drained every other compile.
        let exclusive = false;
        if let Some(log) = &self.estimate_log {
            crate::memory_estimate::shadow_with_history(
                log,
                request.family() == zccache::compiler::CompilerFamily::Rustc,
                request.args(),
                exclusive,
                self.unit_history.as_ref(),
            );
        }
        Ok(exclusive)
    }

    fn acquire<'a>(
        &'a self,
        request: HostCompilerRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<HostAdmissionPermit, HostAdmissionError>> + Send + 'a>>
    {
        let (weight, full_width) = self.weight_for(&request);
        Box::pin(async move {
            self.acquire_weighted(weight, full_width)
                .await
                .map(HostAdmissionPermit::new)
        })
    }
}

/// A resident lease's slots; releases them (and their accounting) on drop.
#[derive(Debug)]
pub struct ResidentPermit {
    _permit: OwnedSemaphorePermit,
    slots: usize,
    reserved: Arc<AtomicUsize>,
}

impl Drop for ResidentPermit {
    fn drop(&mut self) {
        self.reserved.fetch_sub(self.slots, Ordering::Relaxed);
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResidentCapacityError {
    #[error("resident capacity requires at least one permit")]
    Zero,
    #[error(
        "resident capacity reservation of {requested} permits would leave no compiler slot (maximum capacity is {max})"
    )]
    ExhaustsCompilerCapacity { requested: u32, max: usize },
    #[error("compiler capacity semaphore closed: {0}")]
    Closed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn no_reservation_allows_full_compiler_concurrency() {
        let admission = ResidentCompileAdmission::new(4);
        let mut compilers = Vec::new();
        for expected_available in (0..4).rev() {
            compilers.push(admission.acquire_compiler().await.expect("compiler permit"));
            assert_eq!(admission.available_permits(), expected_available);
        }
        assert_eq!(compilers.len(), 4);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_reservation_reduces_and_release_restores_compiler_capacity() {
        let admission = ResidentCompileAdmission::new(5);
        let resident = admission
            .acquire_resident(2)
            .await
            .expect("resident reservation");
        assert_eq!(admission.available_permits(), 3);

        let mut compilers = Vec::new();
        for expected_available in (0..3).rev() {
            compilers.push(admission.acquire_compiler().await.expect("compiler permit"));
            assert_eq!(admission.available_permits(), expected_available);
        }

        drop(compilers);
        assert_eq!(admission.available_permits(), 3);
        drop(resident);
        assert_eq!(admission.available_permits(), 5);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_reservation_rejects_zero_and_the_last_compiler_slot() {
        let admission = ResidentCompileAdmission::new(4);
        assert!(matches!(
            admission.acquire_resident(0).await,
            Err(ResidentCapacityError::Zero)
        ));
        assert!(matches!(
            admission.acquire_resident(4).await,
            Err(ResidentCapacityError::ExhaustsCompilerCapacity { .. })
        ));
        assert!(matches!(
            admission.acquire_resident(5).await,
            Err(ResidentCapacityError::ExhaustsCompilerCapacity { .. })
        ));
        assert_eq!(admission.available_permits(), 4);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn a_weighted_unit_holds_k_slots_and_leaves_the_rest_running() {
        // soldr#4331: a heavy unit takes 3 of 10 slots, not the whole daemon.
        let admission = ResidentCompileAdmission::new(10);
        let heavy = admission
            .acquire_weighted(3, false)
            .await
            .expect("weighted permit");
        assert_eq!(admission.available_permits(), 7);
        let mut light = Vec::new();
        for _ in 0..7 {
            light.push(admission.acquire_compiler().await.expect("light permit"));
        }
        assert_eq!(admission.available_permits(), 0);
        drop(heavy);
        assert_eq!(admission.available_permits(), 3);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_leases_are_tracked_and_released() {
        let admission = ResidentCompileAdmission::new(10);
        let lease = admission.acquire_resident(4).await.expect("lease");
        assert_eq!(admission.resident_reserved.load(Ordering::Relaxed), 4);
        drop(lease);
        assert_eq!(admission.resident_reserved.load(Ordering::Relaxed), 0);
        assert_eq!(admission.available_permits(), 10);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn cold_start_heavy_unit_never_exceeds_usable_slots() {
        // The cold-start weight depends on this host's memory; whatever it
        // is, it never exceeds the slots resident leases leave free.
        let admission = ResidentCompileAdmission::new(10);
        let args: Vec<String> = ["--crate-name", "kernal_api", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let (weight, _) = admission.weight_for_args(true, &args);
        assert!((1..=10).contains(&weight));
        let _lease = admission.acquire_resident(8).await.expect("lease");
        assert!(admission.weight_for_args(true, &args).0 <= 2);
        assert_eq!(admission.weight_for_args(false, &args), (1, false));
        let light: Vec<String> = ["--crate-name", "serde", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(admission.weight_for_args(true, &light), (1, false));
    }
}
