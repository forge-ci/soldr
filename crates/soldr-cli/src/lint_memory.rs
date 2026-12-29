//! How many `soldr lint` checks may run at once for the memory there is
//! (soldr#5373, soldr#5558).
//!
//! Without a visible cgroup limit, one lint plans with a 16 GiB floor on
//! moderate hosts and scales safely to 50% of `MemAvailable` on high-RAM
//! hosts so sibling jobs keep the remaining headroom.
//! `SOLDR_LINT_MEMORY_BUDGET_MIB` replaces that default for lint checks only;
//! test threads, compile slots and the daemon do not read it. No setting plans
//! above what is really free.

use crate::ci_test::test_admission::{has_memory_boundary, read_memory, MemorySource};
use crate::core::{EnvKey, SoldrError};
use std::path::Path;

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const DEFAULT_LINT_MEMORY_BYTES: u64 = 16 * GIB;
/// Multi-worktree-safe default ceiling on hosts without a visible cgroup limit
/// so one worktree on a 128–256 GiB workstation does not claim 50% of host RAM
/// while sibling worktrees run concurrently (LINT-02 / soldr#5767).
const DEFAULT_UNBOUNDED_MEMORY_CEILING_BYTES: u64 = 32 * GIB;
const STEP_MEMORY_BYTES: u64 = 4 * GIB;
/// Peaks of 9.5, 14.2, 22.0 and 26.9 GiB with 1, 2, 3 and 5 overlapping Dylint
/// checks of a large workspace: about 6 GiB plus 4 to 5 GiB each.
const DYLINT_BASE_MEMORY_BYTES: u64 = 6 * GIB;
const DYLINT_STEP_MEMORY_BYTES: u64 = 5 * GIB;

/// Unbounded-host default memory budget policy (soldr#5373, soldr#5558,
/// LINT-02 / soldr#5767).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnboundedMemoryPolicy {
    pub(crate) floor_bytes: u64,
    pub(crate) ceiling_bytes: u64,
    pub(crate) free_share_numerator: u64,
    pub(crate) free_share_denominator: u64,
}

pub(crate) const DEFAULT_UNBOUNDED_MEMORY_POLICY: UnboundedMemoryPolicy = UnboundedMemoryPolicy {
    floor_bytes: DEFAULT_LINT_MEMORY_BYTES,
    ceiling_bytes: DEFAULT_UNBOUNDED_MEMORY_CEILING_BYTES,
    free_share_numerator: 1,
    free_share_denominator: 2,
};

impl UnboundedMemoryPolicy {
    pub(crate) const fn default_budget_for_free(self, free: u64) -> (u64, &'static str) {
        let raw_scaled =
            (free / self.free_share_denominator).saturating_mul(self.free_share_numerator);
        let scaled = if raw_scaled > self.ceiling_bytes {
            self.ceiling_bytes
        } else {
            raw_scaled
        };
        if scaled > self.floor_bytes {
            (scaled, "scaled default without a visible memory limit")
        } else {
            (self.floor_bytes, "default without a visible memory limit")
        }
    }
}

/// Lanes of one parallel lint wave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LintPlan {
    /// Checks of any kind at once.
    pub(crate) lanes: usize,
    /// Dylint checks at once, at most `lanes`.
    pub(crate) dylint: usize,
    /// One line for the lint log: the number used and where it came from.
    pub(crate) note: String,
}

/// Memory one lint plans with, and the reason for that number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LintBudget {
    pub(crate) bytes: Option<u64>,
    pub(crate) source: &'static str,
}

/// `SOLDR_LINT_MEMORY_BUDGET_MIB` in bytes. Unset or empty means the default;
/// anything else must be a positive number of MiB.
pub(crate) fn parse_budget(raw: Option<&str>) -> Result<Option<u64>, SoldrError> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    raw.parse::<u64>()
        .ok()
        .filter(|&mib| mib > 0)
        .and_then(|mib| mib.checked_mul(MIB))
        .map(Some)
        .ok_or_else(|| {
            SoldrError::Other(format!(
                "{} must be a positive whole number of MiB, got `{raw}`",
                EnvKey::SoldrLintMemoryBudgetMib.name()
            ))
        })
}

/// The smaller of what the lint may use and what is free. `bounded` says that
/// a finite limit is visible, so the free figure is this job's own.
pub(crate) fn lint_budget(
    configured: Option<u64>,
    available: Option<u64>,
    available_source: MemorySource,
    bounded: bool,
) -> LintBudget {
    let wanted = match configured {
        Some(bytes) => Some((bytes, EnvKey::SoldrLintMemoryBudgetMib.name())),
        None if bounded => None,
        None => available.map(|free| DEFAULT_UNBOUNDED_MEMORY_POLICY.default_budget_for_free(free)),
    };
    match (wanted, available) {
        (Some((bytes, source)), Some(free)) if bytes <= free => LintBudget {
            bytes: Some(bytes),
            source,
        },
        (_, Some(free)) => LintBudget {
            bytes: Some(free),
            source: available_source.describe(),
        },
        (_, None) => LintBudget {
            bytes: configured,
            source: configured.map_or(available_source.describe(), |_| {
                EnvKey::SoldrLintMemoryBudgetMib.name()
            }),
        },
    }
}

/// Files a check leaves in its target folder, when those are in memory too.
fn step_files_bytes(files_in_memory: bool) -> u64 {
    if files_in_memory {
        crate::lint_steps_parallel::ESTIMATED_CROSS_TARGET_DIR_BYTES
    } else {
        0
    }
}

pub(crate) fn compute_lanes(
    wave_len: usize,
    cpus: usize,
    budget: Option<u64>,
    files_in_memory: bool,
) -> usize {
    if wave_len <= 1 || cpus < 4 {
        return wave_len.min(1);
    }
    // soldr#4778: no static worker cap; `soldr-daemon` admission governs CPU
    // and compile memory, and this keeps the 4 GiB-per-check floor.
    let fitting = match budget {
        Some(bytes) => {
            usize::try_from(bytes / (STEP_MEMORY_BYTES + step_files_bytes(files_in_memory)))
                .unwrap_or(usize::MAX)
        }
        None => 2,
    };
    fitting.min(wave_len).min(cpus).max(1)
}

/// Bound Dylint checks separately: each loads the whole workspace into a
/// compiler of its own.
pub(crate) fn compute_dylint(lanes: usize, budget: Option<u64>, files_in_memory: bool) -> usize {
    let Some(budget) = budget else {
        return 1;
    };
    let per_step = DYLINT_STEP_MEMORY_BYTES + step_files_bytes(files_in_memory);
    usize::try_from(budget.saturating_sub(DYLINT_BASE_MEMORY_BYTES) / per_step)
        .unwrap_or(usize::MAX)
        .min(lanes)
        .max(1)
}

pub(crate) fn plan(
    wave_len: usize,
    cpus: usize,
    budget: LintBudget,
    files_in_memory: bool,
) -> LintPlan {
    let lanes = compute_lanes(wave_len, cpus, budget.bytes, files_in_memory);
    let dylint = compute_dylint(lanes, budget.bytes, files_in_memory);
    let amount = budget.bytes.map_or("unknown".to_string(), |bytes| {
        format!("{} MiB", bytes / MIB)
    });
    let place = if files_in_memory {
        "may be in memory"
    } else {
        "on disk"
    };
    LintPlan {
        lanes,
        dylint,
        note: format!(
            "soldr lint: memory plan {amount} ({}), target files {place}: {lanes} of {wave_len} checks at once, at most {dylint} Dylint",
            budget.source
        ),
    }
}

/// Plan a wave of `wave_len` checks. `SOLDR_LINT_PARALLELISM` stays
/// authoritative for both numbers.
pub(crate) fn resolve_lint_plan(wave_len: usize, cwd: &Path) -> Result<LintPlan, SoldrError> {
    let configured = parse_budget(EnvKey::SoldrLintMemoryBudgetMib.var().ok().as_deref())?;
    let explicit = EnvKey::SoldrLintParallelism
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&value| value > 0);
    if let Some(explicit) = explicit {
        let lanes = explicit.min(wave_len);
        return Ok(LintPlan {
            lanes,
            dylint: lanes,
            note: format!(
                "soldr lint: {lanes} of {wave_len} checks at once, Dylint included ({}); memory is not considered",
                EnvKey::SoldrLintParallelism.name()
            ),
        });
    }
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    let memory = read_memory(None);
    let budget = lint_budget(
        configured,
        memory.available_bytes,
        memory.source,
        has_memory_boundary(),
    );
    let target_dir = crate::lint_steps_parallel::find_base_target_dir(cwd);
    let files_in_memory = crate::platform::fs::volume::may_use_memory(&target_dir);
    Ok(plan(wave_len, cpus, budget, files_in_memory))
}

#[cfg(test)]
#[path = "lint_memory_tests.rs"]
mod tests;
