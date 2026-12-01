//! Shared compiler capacity for cache misses and resident compiler processes.
use crate::adaptive_admission::{
    capacity::{Capacity, Permit},
    codegen_cost, compile_cost, metadata_only, Target,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use zccache::embedded::{
    HostAdmissionClassifier, HostAdmissionError, HostAdmissionPermit, HostCompilerRequest,
};

/// The daemon-owned capacity shared by cache-miss compilers and resident work.
#[derive(Debug)]
pub(crate) struct ResidentCompileAdmission {
    capacity: Arc<Capacity>,
    /// soldr#3152 shadow mode: where each admitted Rust compile's estimated
    /// peak memory is logged. `None` disables the log.
    estimate_log: Option<std::path::PathBuf>,
    /// soldr#3152 step 4: each unit's remembered peak, logged in shadow mode.
    unit_history: Option<crate::daemon::unit_memory_history::UnitMemoryHistory>,
}

impl ResidentCompileAdmission {
    #[cfg(test)]
    pub(crate) fn new(max: usize) -> Self {
        Self::with_target(Target {
            floor: max,
            ceiling: max,
            memory: Default::default(),
            logical_cpus: 16,
        })
    }

    pub(crate) fn with_target(target: Target) -> Self {
        let capacity = Arc::new(Capacity::new(target));
        Capacity::start_sampling(&capacity);
        Self {
            capacity,
            estimate_log: None,
            unit_history: None,
        }
    }

    pub(crate) fn adaptive_status(
        &self,
    ) -> Option<crate::core::wire::proto::WireAdaptiveAdmission> {
        self.capacity.status()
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

    #[cfg(test)]
    pub(crate) async fn acquire_compiler(&self) -> Result<Permit, HostAdmissionError> {
        self.acquire_weighted(1, false, 2).await
    }

    /// Reserve whole slots while leaving at least one floor slot for compilers.
    pub(crate) async fn acquire_resident(
        &self,
        permits: u32,
    ) -> Result<ResidentPermit, ResidentCapacityError> {
        let max = self.capacity.target.floor;
        if permits == 0 {
            return Err(ResidentCapacityError::Zero);
        }
        if permits as usize >= max {
            return Err(ResidentCapacityError::ExhaustsCompilerCapacity {
                requested: permits,
                max,
            });
        }
        Ok(ResidentPermit {
            _permit: self
                .capacity
                .acquire(permits as usize * self.capacity.units_per_slot(), true)
                .await,
        })
    }

    /// Estimate against a share of the ceiling. That keeps a slot's memory
    /// budget stable as the CPU budget grows. Metadata is discounted only if
    /// it fits within half a share.
    fn weight_for_args(&self, weighable: bool, args: &[String]) -> u32 {
        if !weighable {
            return 1;
        }
        let ceiling = self
            .capacity
            .target
            .ceiling
            .saturating_mul(self.capacity.units_per_slot());
        let memory_units = u32::try_from(ceiling).unwrap_or(u32::MAX);
        let unit_key = crate::memory_estimate::unit_key(args);
        let remembered = match (self.unit_history.as_ref(), unit_key.as_deref()) {
            // soldr#3686: right after a restart, wait (bounded) for the warm
            // load so the trusted history is not answered from an empty map.
            (Some(history), Some(key)) => history
                .lookup_after_load(key, crate::daemon::unit_memory_history::ADMISSION_LOAD_WAIT),
            _ => None,
        };
        if crate::history_admission::is_trusted(remembered) {
            if crate::history_admission::worth_probing(remembered) {
                let snapshot = soldr_platform::host::resources::HostResourceSnapshot::capture();
                let available = crate::history_admission::available_bytes(&snapshot);
                crate::history_admission::history_weight(remembered, available, memory_units)
                    .unwrap_or(memory_units)
            } else {
                1
            }
        } else if crate::amalgamation::cold_start_requires_full_width(args) {
            let snapshot = soldr_platform::host::resources::HostResourceSnapshot::capture();
            crate::history_admission::cold_start_weight(
                crate::history_admission::available_bytes(&snapshot),
                memory_units,
            )
        } else {
            1
        }
    }

    async fn acquire_weighted(
        &self,
        weight: u32,
        metadata: bool,
        codegen: usize,
    ) -> Result<Permit, HostAdmissionError> {
        let units = compile_cost(weight, metadata, self.capacity.target.adaptive(), codegen);
        crate::admission_progress::queued(units.div_ceil(self.capacity.units_per_slot()) as u32);
        let mut permit = self.capacity.acquire(units, false).await;
        permit.request = crate::admission_progress::acquired(
            permit.units,
            self.capacity.units_per_slot(),
            permit.full_width,
        );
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
        let rust =
            request.family() == zccache::compiler::CompilerFamily::Rustc && !request.is_exclusive();
        let args = request.args();
        let weight = self.weight_for_args(rust, args);
        let metadata = rust && metadata_only(args);
        let target = self.capacity.target;
        let codegen = if target.adaptive() && rust && !metadata {
            codegen_cost(args, target.logical_cpus)
        } else {
            2
        };
        Box::pin(async move {
            self.acquire_weighted(weight, metadata, codegen)
                .await
                .map(HostAdmissionPermit::new)
        })
    }
}

/// A resident lease's slots; releases them (and their accounting) on drop.
#[derive(Debug)]
pub struct ResidentPermit {
    _permit: Permit,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResidentCapacityError {
    #[error("resident capacity requires at least one permit")]
    Zero,
    #[error(
        "resident capacity reservation of {requested} permits would leave no compiler slot (maximum capacity is {max})"
    )]
    ExhaustsCompilerCapacity { requested: u32, max: usize },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_reservation_allows_full_compiler_concurrency() {
        let admission = ResidentCompileAdmission::new(4);
        let mut compilers = Vec::new();
        for expected_available in (0..4).rev() {
            compilers.push(admission.acquire_compiler().await.expect("compiler permit"));
            assert_eq!(admission.available_permits(), expected_available);
        }
        assert_eq!(compilers.len(), 4);
    }

    #[tokio::test]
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

    #[tokio::test]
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

    #[tokio::test]
    async fn a_weighted_unit_holds_k_slots_and_leaves_the_rest_running() {
        // soldr#4331: a heavy unit takes 3 of 10 slots, not the whole daemon.
        let admission = ResidentCompileAdmission::new(10);
        let heavy = admission
            .acquire_weighted(3, false, 2)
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

    #[tokio::test]
    async fn resident_leases_are_tracked_and_released() {
        let admission = ResidentCompileAdmission::new(10);
        let lease = admission.acquire_resident(4).await.expect("lease");
        assert_eq!(admission.capacity.resident_slots(), 4);
        drop(lease);
        assert_eq!(admission.capacity.resident_slots(), 0);
        assert_eq!(admission.available_permits(), 10);
    }

    #[tokio::test]
    async fn cold_start_heavy_unit_never_exceeds_usable_slots() {
        // The cold-start weight depends on this host's memory; whatever it
        // is, it never exceeds the slots resident leases leave free.
        let admission = ResidentCompileAdmission::new(10);
        let args: Vec<String> = ["--crate-name", "kernal_api", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let weight = admission.weight_for_args(true, &args);
        assert!((1..=10).contains(&weight));
        let _lease = admission.acquire_resident(8).await.expect("lease");
        assert!(
            admission
                .acquire_weighted(weight, false, 2)
                .await
                .unwrap()
                .units
                <= 2
        );
        assert_eq!(admission.weight_for_args(false, &args), 1);
        let light: Vec<String> = ["--crate-name", "serde", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(admission.weight_for_args(true, &light), 1);
    }
}
