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
use std::num::NonZeroU64;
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
/// LINT-02 / soldr#5767, `ADV5-09`).
///
/// Uses [`NonZeroU64`] for `free_share_denominator` so zero-division panics are
/// impossible at compile time, and enforces `floor_bytes <= ceiling_bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UnboundedMemoryPolicy {
    pub(crate) floor_bytes: u64,
    pub(crate) ceiling_bytes: u64,
    pub(crate) free_share_numerator: u64,
    pub(crate) free_share_denominator: NonZeroU64,
}

pub(crate) const DEFAULT_UNBOUNDED_MEMORY_POLICY: UnboundedMemoryPolicy = UnboundedMemoryPolicy {
    floor_bytes: DEFAULT_LINT_MEMORY_BYTES,
    ceiling_bytes: DEFAULT_UNBOUNDED_MEMORY_CEILING_BYTES,
    free_share_numerator: 1,
    free_share_denominator: NonZeroU64::new(2).unwrap(),
};

impl UnboundedMemoryPolicy {
    /// Smart constructor enforcing `floor_bytes <= ceiling_bytes` (`ADV5-09`).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "validated constructor for policy callers and tests"
        )
    )]
    pub(crate) const fn new(
        floor_bytes: u64,
        ceiling_bytes: u64,
        free_share_numerator: u64,
        free_share_denominator: NonZeroU64,
    ) -> Option<Self> {
        if floor_bytes > ceiling_bytes {
            return None;
        }
        Some(Self {
            floor_bytes,
            ceiling_bytes,
            free_share_numerator,
            free_share_denominator,
        })
    }

    #[cfg(test)]
    pub(crate) const fn default_budget_for_free(self, free: u64) -> (u64, &'static str) {
        self.default_budget_for_free_with_peers(free, 1)
    }

    /// Compute an unbounded-host default budget scaled by `active_peers`
    /// (concurrently building/linting worktrees on this host, `ADV5-09`) so
    /// 8 concurrent worktrees stay within a bounded host memory ceiling instead
    /// of each claiming 32 GiB independently.
    pub(crate) const fn default_budget_for_free_with_peers(
        self,
        free: u64,
        active_peers: usize,
    ) -> (u64, &'static str) {
        let effective_ceiling = if self.ceiling_bytes >= self.floor_bytes {
            self.ceiling_bytes
        } else {
            self.floor_bytes
        };
        let peers = if active_peers <= 1 {
            1u64
        } else {
            active_peers as u64
        };
        let per_peer_free = free / peers;
        let denom = self.free_share_denominator.get();
        let raw_scaled = (per_peer_free / denom).saturating_mul(self.free_share_numerator);
        let peer_ceiling = if peers == 1 {
            effective_ceiling
        } else {
            let divided = effective_ceiling / peers;
            if divided < STEP_MEMORY_BYTES {
                STEP_MEMORY_BYTES
            } else {
                divided
            }
        };
        let peer_floor = if peers == 1 {
            self.floor_bytes
        } else {
            let divided = self.floor_bytes / peers;
            if divided < STEP_MEMORY_BYTES {
                STEP_MEMORY_BYTES
            } else {
                divided
            }
        };
        let scaled = if raw_scaled > peer_ceiling {
            peer_ceiling
        } else {
            raw_scaled
        };
        if peers > 1 {
            let bounded = if scaled > peer_floor {
                scaled
            } else {
                peer_floor
            };
            (
                bounded,
                "peer-scaled default without a visible memory limit",
            )
        } else if scaled > peer_floor {
            (scaled, "scaled default without a visible memory limit")
        } else {
            (peer_floor, "default without a visible memory limit")
        }
    }
}

/// Lanes of one parallel lint wave.
///
/// Invariant enforced by [`LintPlan::new`]: `dylint <= lanes` (and when
/// `lanes == 0`, `dylint == 0`, `ADV5-09`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LintPlan {
    /// Checks of any kind at once.
    pub(crate) lanes: usize,
    /// Dylint checks at once, at most `lanes`.
    pub(crate) dylint: usize,
    /// One line for the lint log: the number used and where it came from.
    pub(crate) note: String,
}

impl LintPlan {
    /// Smart constructor guaranteeing `dylint <= lanes` (`ADV5-09`).
    pub(crate) fn new(lanes: usize, dylint: usize, note: String) -> Self {
        Self {
            lanes,
            dylint: dylint.min(lanes),
            note,
        }
    }
}

/// Count currently active peer build/lint sessions holding advisory locks in
/// `<soldr_root>/build-leases/` (`ADV5-09`), returning at least `1`.
pub(crate) fn active_peer_worktrees() -> usize {
    let Ok(paths) = crate::core::SoldrPaths::new() else {
        return 1;
    };
    active_peer_worktrees_in(&paths.root.join("build-leases"))
}

pub(crate) fn active_peer_worktrees_in(lease_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(lease_dir) else {
        return 1;
    };
    let mut active = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("lock") {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        else {
            continue;
        };
        match kernal_api::fs_try_lock_exclusive(&file) {
            Ok(()) => {
                let _ = kernal_api::fs_unlock(&file);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || kernal_api::platform::fs::is_lock_conflict(&error) =>
            {
                active += 1;
            }
            Err(_) => {}
        }
    }
    active.max(1)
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
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: format!(
                "{} must be a positive whole number of MiB, got `{raw}`",
                EnvKey::SoldrLintMemoryBudgetMib.name()
            ),
        })
}

/// The smaller of what the lint may use and what is free. `bounded` says that
/// a finite limit is visible, so the free figure is this job's own.
#[cfg(test)]
pub(crate) fn lint_budget(
    configured: Option<u64>,
    available: Option<u64>,
    available_source: MemorySource,
    bounded: bool,
) -> LintBudget {
    lint_budget_for_peers(configured, available, available_source, bounded, 1)
}

pub(crate) fn lint_budget_for_peers(
    configured: Option<u64>,
    available: Option<u64>,
    available_source: MemorySource,
    bounded: bool,
    active_peers: usize,
) -> LintBudget {
    let wanted = match configured {
        Some(bytes) => Some((bytes, EnvKey::SoldrLintMemoryBudgetMib.name())),
        None if bounded => None,
        None => available.map(|free| {
            DEFAULT_UNBOUNDED_MEMORY_POLICY.default_budget_for_free_with_peers(free, active_peers)
        }),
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
/// compiler of its own. Always preserves `dylint <= lanes` (`ADV5-09`).
pub(crate) fn compute_dylint(lanes: usize, budget: Option<u64>, files_in_memory: bool) -> usize {
    if lanes == 0 {
        return 0;
    }
    let Some(budget) = budget else {
        return 1.min(lanes);
    };
    let per_step = DYLINT_STEP_MEMORY_BYTES + step_files_bytes(files_in_memory);
    usize::try_from(budget.saturating_sub(DYLINT_BASE_MEMORY_BYTES) / per_step)
        .unwrap_or(usize::MAX)
        .max(1)
        .min(lanes)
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
    LintPlan::new(
        lanes,
        dylint,
        format!(
            "soldr lint: memory plan {amount} ({}), target files {place}: {lanes} of {wave_len} checks at once, at most {dylint} Dylint",
            budget.source
        ),
    )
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
        return Ok(LintPlan::new(
            lanes,
            lanes,
            format!(
                "soldr lint: {lanes} of {wave_len} checks at once, Dylint included ({}); memory is not considered",
                EnvKey::SoldrLintParallelism.name()
            ),
        ));
    }
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    let memory = read_memory(None);
    let bounded = has_memory_boundary();
    let peers = if bounded { 1 } else { active_peer_worktrees() };
    let budget = lint_budget_for_peers(
        configured,
        memory.available_bytes,
        memory.source,
        bounded,
        peers,
    );
    let target_dir = crate::lint_steps_parallel::find_base_target_dir(cwd);
    let files_in_memory = crate::platform::fs::volume::may_use_memory(&target_dir);
    Ok(plan(wave_len, cpus, budget, files_in_memory))
}

#[cfg(test)]
#[path = "lint_memory_tests.rs"]
mod tests;
