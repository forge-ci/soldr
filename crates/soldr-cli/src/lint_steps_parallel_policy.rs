//! Cross-target concurrency caps and per-lane `CARGO_BUILD_JOBS` policy
//! helpers for [`super`] (soldr#5122, #5338, #5479, #5558, LINT-02 / #5767).

use crate::cargo_front_door;
use crate::core::CommandEnvExt as _;
use std::path::Path;
use std::process::Command;

pub(super) const GIB: u64 = 1024 * 1024 * 1024;
/// Finished Dylint directories of large workspaces reach 2.1 GiB (soldr#5338).
pub(crate) const ESTIMATED_CROSS_TARGET_DIR_BYTES: u64 = 3 * GIB;
const WORKSPACE_DISK_HEADROOM_BYTES: u64 = 2 * GIB;
const CI_MAX_CROSS_TARGETS: usize = 2;
/// Free space from which `CI_MAX_CROSS_TARGETS` no longer applies on small
/// hosted runners. Forge Dell and high-vCPU hosts use `disk_cap` directly
/// instead of this threshold (soldr#5558).
const AMPLE_CI_DISK_BYTES: u64 = 128 * GIB;
const HIGH_VCPU_THRESHOLD: usize = 16;
const DEFAULT_MAX_CROSS_TARGETS: usize = 3;
/// Cap unbounded local high-vCPU cross-target fan-out so parallel worktrees on
/// one workstation do not simultaneously launch 12+ disjoint target trees
/// unless `SOLDR_LINT_MAX_CROSS_TARGETS` is explicit or running on Forge Dell
/// / ample-disk CI (LINT-02 / soldr#5767).
pub(super) const DEFAULT_HIGH_VCPU_MAX_CROSS_TARGETS: usize = 8;
/// Floor for per-lane `CARGO_BUILD_JOBS` when running multiple concurrent lint
/// lanes so N parallel Cargo children do not oversubscribe the host across
/// multiple worktrees (`ADV5-09`).
const MIN_PER_LANE_CARGO_BUILD_JOBS: usize = 1;

/// Typed cross-target concurrency policy thresholds (soldr#5122, soldr#5338,
/// soldr#5479, soldr#5558, LINT-02 / soldr#5767).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrossTargetConcurrencyPolicy {
    pub(crate) estimated_dir_bytes: u64,
    pub(crate) disk_headroom_bytes: u64,
    pub(crate) ample_ci_disk_bytes: u64,
    pub(crate) high_vcpu_threshold: usize,
    pub(crate) ci_max_cross_targets: usize,
    pub(crate) default_max_cross_targets: usize,
    pub(crate) high_vcpu_max_cross_targets: usize,
}

pub(crate) const DEFAULT_CROSS_TARGET_POLICY: CrossTargetConcurrencyPolicy =
    CrossTargetConcurrencyPolicy {
        estimated_dir_bytes: ESTIMATED_CROSS_TARGET_DIR_BYTES,
        disk_headroom_bytes: WORKSPACE_DISK_HEADROOM_BYTES,
        ample_ci_disk_bytes: AMPLE_CI_DISK_BYTES,
        high_vcpu_threshold: HIGH_VCPU_THRESHOLD,
        ci_max_cross_targets: CI_MAX_CROSS_TARGETS,
        default_max_cross_targets: DEFAULT_MAX_CROSS_TARGETS,
        high_vcpu_max_cross_targets: DEFAULT_HIGH_VCPU_MAX_CROSS_TARGETS,
    };

/// Eagerly parsed hardware & environment snapshot for cross-target concurrency
/// (soldr#5479, soldr#5558).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrossTargetConcurrencyInput {
    pub(crate) concurrency: usize,
    pub(crate) cpu_count: usize,
    pub(crate) available_disk_bytes: Option<u64>,
    pub(crate) is_ci: bool,
    pub(crate) is_forge_dell: bool,
    pub(crate) explicit: Option<usize>,
}

/// Bound simultaneous disjoint `target/lint-targets/*` directories (soldr#5122,
/// soldr#5338, soldr#5479, soldr#5558) from workspace free space, CI/Dell/vCPU
/// policy, and explicit override.
///
/// On a Forge Dell (whose `@soldr-gates` volume carries a 96 GiB `DISK_LIMIT`)
/// or high-vCPU (`>= 16`) host with known free space, `disk_cap` and
/// `concurrency` govern directly instead of gating on the `128 GiB` cliff;
/// small hosted CI runners still require `>= 128 GiB` free to lift
/// `CI_MAX_CROSS_TARGETS`.
pub(crate) fn compute_max_cross_targets_from_input(input: CrossTargetConcurrencyInput) -> usize {
    compute_max_cross_targets_with_policy(input, DEFAULT_CROSS_TARGET_POLICY)
}

pub(crate) fn compute_max_cross_targets_with_policy(
    input: CrossTargetConcurrencyInput,
    policy: CrossTargetConcurrencyPolicy,
) -> usize {
    let concurrency = input.concurrency.max(1);
    if let Some(cap) = input.explicit.filter(|&value| value > 0) {
        return cap.min(concurrency).max(1);
    }
    let has_disk_probe = input.available_disk_bytes.is_some();
    let ample_ci_disk = input
        .available_disk_bytes
        .is_some_and(|bytes| bytes >= policy.ample_ci_disk_bytes);
    let high_vcpu = input.cpu_count >= policy.high_vcpu_threshold;
    let policy_cap = if has_disk_probe && (input.is_forge_dell || (input.is_ci && ample_ci_disk)) {
        concurrency
    } else if has_disk_probe && high_vcpu {
        policy.high_vcpu_max_cross_targets
    } else if input.is_ci {
        policy.ci_max_cross_targets
    } else {
        policy.default_max_cross_targets
    };
    let disk_cap = match input.available_disk_bytes {
        Some(bytes) => {
            let usable = bytes.saturating_sub(policy.disk_headroom_bytes);
            usize::try_from((usable / policy.estimated_dir_bytes.max(1)).max(1))
                .unwrap_or(usize::MAX)
        }
        None => policy_cap,
    };
    concurrency.min(policy_cap).min(disk_cap).max(1)
}

/// Bound simultaneous disjoint `target/lint-targets/*` directories (soldr#5122)
/// from workspace free space, CI vs local policy, and explicit override.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by lint_steps_parallel unit tests")
)]
pub(crate) fn compute_max_cross_targets(
    concurrency: usize,
    available_disk_bytes: Option<u64>,
    is_ci: bool,
    explicit: Option<usize>,
) -> usize {
    compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
        concurrency,
        cpu_count: 4,
        available_disk_bytes,
        is_ci,
        is_forge_dell: false,
        explicit,
    })
}

pub(super) fn resolve_max_cross_targets(concurrency: usize, base_target_dir: &Path) -> usize {
    let explicit = crate::core::EnvKey::SoldrLintMaxCrossTargets
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&value| value > 0);
    let is_ci = crate::core::EnvKey::Ci
        .var()
        .ok()
        .is_some_and(|value| crate::core::env_flag::foreign_flag_value(&value));
    let is_forge_dell = [
        crate::core::EnvKey::ForgeCi,
        crate::core::EnvKey::SoldrRemoteGate,
        crate::core::EnvKey::SoldrForgeWorkerBuild,
    ]
    .iter()
    .any(|key| {
        key.var()
            .ok()
            .is_some_and(|value| crate::core::env_flag::flag_value(&value))
    });
    let cpu_count = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let probe = cargo_front_door::existing_filesystem_probe_path_normalized(base_target_dir);
    let available_disk_bytes = cargo_front_door::available_space(probe.as_path()).ok();
    compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
        concurrency,
        cpu_count,
        available_disk_bytes,
        is_ci,
        is_forge_dell,
        explicit,
    })
}

/// Compute the per-lane `CARGO_BUILD_JOBS` cap for a parallel lint wave
/// (LINT-02 / soldr#5767, `ADV5-09`).
///
/// When `active_lanes > 1`, bounds each concurrent Cargo child to
/// `max(1, compile_slots / active_lanes)` so N concurrent Cargo processes do
/// not spawn `N * cpus` blocked `soldr-dylint` / `rustc` wrapper children even
/// under 8-worktree host contention. Returns `None` for single-lane waves or
/// when the caller explicitly set `CARGO_BUILD_JOBS` or passed `-j` / `--jobs`.
pub(crate) fn compute_per_lane_cargo_build_jobs(
    active_lanes: usize,
    compile_slots: usize,
    explicit_env: Option<&str>,
    args: &[String],
) -> Option<usize> {
    if active_lanes <= 1 {
        return None;
    }
    if explicit_env.is_some_and(|raw| !raw.trim().is_empty()) {
        return None;
    }
    if has_explicit_jobs_arg(args) {
        return None;
    }
    Some((compile_slots.max(1) / active_lanes).max(MIN_PER_LANE_CARGO_BUILD_JOBS))
}

fn has_explicit_jobs_arg(args: &[String]) -> bool {
    let is_dylint = cargo_front_door::first_cargo_subcommand(args) == Some("dylint");
    for arg in args {
        if arg == "--" {
            if !is_dylint {
                break;
            }
            continue;
        }
        if arg == "-j"
            || arg == "--jobs"
            || arg.starts_with("--jobs=")
            || (arg.starts_with("-j") && arg.len() > 2)
        {
            return true;
        }
    }
    false
}

/// Pure host-cap + multi-worktree compile slot resolver (`ADV5-09`).
///
/// Honors `SOLDR_HOST_MAX_PARALLEL_COMPILES`, `SOLDR_JOBS`, and active peer
/// build leases so 8 concurrent worktrees divide host compile slots cleanly.
pub(crate) fn resolve_compile_slots_from_inputs(
    soldr_jobs: Option<usize>,
    host_max_parallel: Option<usize>,
    cpus: usize,
    active_peers: usize,
) -> usize {
    let mut host_cap = soldr_jobs.filter(|&v| v > 0).unwrap_or(cpus.max(1));
    if let Some(cap) = host_max_parallel.filter(|&v| v > 0) {
        host_cap = host_cap.min(cap);
    }
    (host_cap / active_peers.max(1)).max(1)
}

pub(super) fn resolve_compile_slots_for_wave() -> usize {
    let soldr_jobs = crate::core::EnvKey::SoldrJobs
        .var()
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&jobs| jobs > 0);
    let host_max_parallel = crate::core::EnvKey::SoldrHostMaxParallelCompiles
        .var()
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&cap| cap > 0);
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let active_peers = crate::lint_memory::active_peer_worktrees();
    resolve_compile_slots_from_inputs(soldr_jobs, host_max_parallel, cpus, active_peers)
}

pub(super) fn apply_per_lane_cargo_build_jobs(
    command: &mut Command,
    args: &[String],
    per_lane_jobs: Option<usize>,
) {
    let Some(jobs) = per_lane_jobs else {
        return;
    };
    if has_explicit_jobs_arg(args) {
        return;
    }
    let already_set = command
        .get_envs()
        .any(|(key, val)| key == std::ffi::OsStr::new("CARGO_BUILD_JOBS") && val.is_some());
    if !already_set {
        command.env_key(crate::core::EnvKey::CargoBuildJobs, jobs.to_string());
    }
}
